//! NAR (Nix ARchive) serialization, bit-for-bit compatible with the pinned
//! daemon / (guix serialization) write-file — the S2 oracle semantics, read
//! off the pin:
//!   - tokens and contents are framed as u64 little-endian length + bytes,
//!     zero-padded to the next 8-byte boundary;
//!   - directory entries are sorted in codepoint order ("." and ".." never
//!     appear: read_dir does not yield them);
//!   - a regular file is "executable" iff (mode & 0o100);
//!   - symlink targets are written verbatim (readlink, no resolution).
//!
//! The serialization streams into any Write — the nar-hash CLI wires it to
//! the SHA-256 hasher so file contents are never buffered whole.
//!
//! td-builder hashes and unpacks store paths with it, and td-admin's service
//! bundle installer includes it by path (SERVICES.md, "Install and update").
//! A crate that does mounts `crate::allocation` as here and, for the tests
//! below, td-fs's `TempDir` module as `crate::test_temp` under `cfg(test)`.
//!
//! The reservations are the caller's: `write_nar_in` and `read_nar_in` take
//! the allowance, and `write_nar` and `read_nar` have none to keep to.

use crate::allocation::{self, Alloc};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

/// A refused reservation, without a diagnostic that would need another.
fn exhausted<E>(_: E) -> io::Error {
    io::ErrorKind::OutOfMemory.into()
}

fn invalid(admission: &Alloc, what: fmt::Arguments<'_>) -> io::Error {
    match allocation::format_in(admission, what) {
        Ok(text) => io::Error::new(io::ErrorKind::InvalidData, text),
        Err(error) => exhausted(error),
    }
}

/// The zero bytes that pad a `len`-byte frame to its 8-byte boundary.
fn padding(len: u64) -> &'static [u8] {
    const ZEROS: &[u8] = &[0; 7];
    let pad = usize::try_from(len.wrapping_neg() % 8).unwrap_or(0);
    ZEROS.get(..pad).unwrap_or(&[])
}

fn write_framed(out: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = bytes.len() as u64;
    out.write_all(&len.to_le_bytes())?;
    out.write_all(bytes)?;
    out.write_all(padding(len))
}

fn write_token(out: &mut impl Write, s: &str) -> io::Result<()> {
    write_framed(out, s.as_bytes())
}

/// Frame a regular file's contents: length header, streamed bytes, padding.
fn write_contents(
    admission: &Alloc,
    out: &mut impl Write,
    path: &Path,
    len: u64,
) -> io::Result<()> {
    write_token(out, "contents")?;
    out.write_all(&len.to_le_bytes())?;
    // The length was framed before streaming; a file that changed since it
    // was inspected would silently corrupt the archive, and one that became
    // a device might never end — refuse instead.
    let changed = || {
        invalid(
            admission,
            format_args!("{}: changed while it was read", path.display()),
        )
    };
    let mut file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(path)?;
    if !file.metadata()?.is_file() {
        return Err(changed());
    }
    let mut buf = [0u8; 65536];
    let mut left = len;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        left = left.checked_sub(n as u64).ok_or_else(changed)?;
        out.write_all(buf.get(..n).unwrap_or(&buf))?;
    }
    if left != 0 {
        return Err(changed());
    }
    out.write_all(padding(len))
}

fn write_node(admission: &Alloc, out: &mut impl Write, path: &Path) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    write_token(out, "(")?;
    let ft = meta.file_type();
    if ft.is_symlink() {
        write_token(out, "type")?;
        write_token(out, "symlink")?;
        write_token(out, "target")?;
        write_framed(out, fs::read_link(path)?.as_os_str().as_bytes())?;
    } else if ft.is_dir() {
        write_token(out, "type")?;
        write_token(out, "directory")?;
        let mut entries: Vec<OsString> = Vec::new();
        for entry in fs::read_dir(path)? {
            allocation::push_in(admission, &mut entries, entry?.file_name()).map_err(exhausted)?;
        }
        entries.sort_unstable();
        for name in entries {
            write_token(out, "entry")?;
            write_token(out, "(")?;
            write_token(out, "name")?;
            write_framed(out, name.as_bytes())?;
            write_token(out, "node")?;
            write_node(admission, out, &child(admission, path, &name)?)?;
            write_token(out, ")")?;
        }
    } else if ft.is_file() {
        write_token(out, "type")?;
        write_token(out, "regular")?;
        if meta.permissions().mode() & 0o100 != 0 {
            write_token(out, "executable")?;
            write_token(out, "")?;
        }
        write_contents(admission, out, path, meta.len())?;
    } else {
        return Err(invalid(
            admission,
            format_args!("{}: unsupported file type for NAR", path.display()),
        ));
    }
    write_token(out, ")")
}

/// `path/name`. `name` is one entry's own name, never absolute, so the join
/// stays below `path`.
fn child(admission: &Alloc, path: &Path, name: &OsStr) -> io::Result<std::path::PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let (path, name) = (path.as_os_str().as_bytes(), name.as_bytes());
    let size = path.len().saturating_add(name.len()).saturating_add(1);
    let mut bytes = allocation::with_capacity_in(admission, size).map_err(exhausted)?;
    for part in [path, b"/", name] {
        allocation::extend_from_slice_in(admission, &mut bytes, part).map_err(exhausted)?;
    }
    Ok(OsString::from_vec(bytes).into())
}

/// Serialize PATH as a NAR into OUT.
pub fn write_nar(out: &mut impl Write, path: &Path) -> io::Result<()> {
    write_nar_in(&Alloc::UNLIMITED, out, path)
}

/// `write_nar` within `admission`'s allowance.
pub fn write_nar_in(admission: &Alloc, out: &mut impl Write, path: &Path) -> io::Result<()> {
    write_token(out, "nix-archive-1")?;
    write_node(admission, out, path)
}

// ---- read side: restore a NAR stream back onto disk (the inverse of write_nar) ----
// Used by the substitute consumer to unpack a fetched NAR into the store, and by the
// service bundle installer. The reader is the exact mirror of the writer above: same
// little-endian length + zero-pad framing, same node grammar. It is strict on purpose — a
// truncated or garbled archive (a corrupted download) must ERROR, never restore a partial
// tree, so the caller can fall back to building. Each of them verifies the NAR hash before
// this runs; the bounds here are defence-in-depth against a malformed stream.

/// Cap on a framed token/name/symlink-target read (file contents stream separately, so
/// they are never bound by this): a larger frame means a corrupt or hostile archive.
const MAX_NAR_TOKEN: u64 = 1 << 20;

/// `O_NOFOLLOW` on Linux/x86-64 (asm-generic `fcntl.h`), spelled here because the engine
/// is `libc`-free. In an `O_CREAT|O_EXCL` open, which already refuses an existing symlink,
/// it is only the belt; opening a directory or a bundle's file relies on it. It is pinned
/// behaviorally by a test, since a bit the kernel merely ignored is indistinguishable from
/// the belt working.
pub const O_NOFOLLOW: i32 = 0o400_000;

/// `O_NONBLOCK` on Linux/x86-64: opening what was a regular file never waits
/// on what replaced it.
pub const O_NONBLOCK: i32 = 0o4_000;

/// `O_DIRECTORY` on Linux/x86-64, beside `O_NOFOLLOW` where a directory this
/// made is opened to set its mode, and pinned by a test as that is.
const O_DIRECTORY: i32 = 0o200_000;

/// Cap on directory nesting. Without it the only bound on the reader's recursion is
/// `PATH_MAX` failing a `create_dir` around 1300 levels down — arithmetic over two
/// unrelated constants rather than a stated limit, and a stack overflow is not a failure
/// this crate can return. No real store path is near this.
const MAX_NAR_DEPTH: u32 = 512;

fn read_u64(input: &mut impl Read) -> io::Result<u64> {
    let mut b = [0u8; 8];
    input.read_exact(&mut b)?;
    Ok(u64::from_le_bytes(b))
}

/// Consume the zero padding that follows a `len`-byte frame, asserting it is zero (a
/// non-zero pad is a malformed archive).
fn read_padding(admission: &Alloc, input: &mut impl Read, len: u64) -> io::Result<()> {
    let want = padding(len);
    let mut b = [0u8; 7];
    let got = b.get_mut(..want.len()).unwrap_or(&mut []);
    input.read_exact(got)?;
    if got != want {
        return Err(invalid(
            admission,
            format_args!("non-zero NAR frame padding"),
        ));
    }
    Ok(())
}

/// Read one framed token/name/target (small, capped). EOF mid-frame errors.
fn read_framed(admission: &Alloc, input: &mut impl Read) -> io::Result<Vec<u8>> {
    let len = read_u64(input)?;
    if len > MAX_NAR_TOKEN {
        return Err(invalid(
            admission,
            format_args!("NAR token of {len} bytes exceeds cap"),
        ));
    }
    let size = usize::try_from(len).map_err(exhausted)?;
    let mut buf = allocation::filled_vec(admission, size, 0u8).map_err(exhausted)?;
    input.read_exact(&mut buf)?;
    read_padding(admission, input, len)?;
    Ok(buf)
}

/// Bytes an archive supplied, shown in a refusal: lossy, so never load-bearing.
struct Shown<'a>(&'a [u8]);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\"{}\"", self.0.escape_ascii())
    }
}

/// Read a framed token and require it to equal WANT.
fn expect(admission: &Alloc, input: &mut impl Read, want: &str) -> io::Result<()> {
    let got = read_framed(admission, input)?;
    if got != want.as_bytes() {
        return Err(invalid(
            admission,
            format_args!("expected NAR token {want:?}, got {}", Shown(&got)),
        ));
    }
    Ok(())
}

/// Stream exactly `n` bytes from INPUT to OUT (read_exact in chunks: a short read at EOF
/// errors, so a truncated contents frame can never be restored as a partial file).
fn copy_n(input: &mut impl Read, out: &mut impl Write, mut n: u64) -> io::Result<()> {
    let mut buf = [0u8; 65536];
    while n > 0 {
        let want = usize::try_from(n).unwrap_or(usize::MAX).min(buf.len());
        let chunk = buf.get_mut(..want).unwrap_or(&mut []);
        input.read_exact(chunk)?;
        out.write_all(chunk)?;
        n = n.saturating_sub(want as u64);
    }
    Ok(())
}

/// Create a regular file at PATH, refusing an existing path rather than writing through
/// it. `O_EXCL` refuses one of any type, a symlink included wherever it points, and
/// `O_NOFOLLOW` says so independently of that. It is the creator's alone until its final
/// mode is set, whatever the umask, so no one else holds a descriptor that could still
/// write it once it is published.
fn create_regular(path: &Path) -> io::Result<fs::File> {
    fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .custom_flags(O_NOFOLLOW)
        .open(path)
}

/// A restored file or directory, still its owner's alone, and the mode it is to have.
/// Set whatever the umask and through the DESCRIPTOR (fchmod): resolving the name a second
/// time would follow a symlink swapped in since the create and hand the mode to whatever
/// it points at — undoing the fail-closed create.
struct Closed(fs::File, u32);

impl Closed {
    /// Open it up, once what must follow it in the archive has.
    fn publish(self) -> io::Result<()> {
        self.0.set_permissions(fs::Permissions::from_mode(self.1))
    }
}

/// Restore one node at PATH, and return what its caller is to open up; a symlink has no
/// mode. Sets CREATED once PATH itself exists, which is what tells
/// `read_nar` whether a failure left work of its own to remove; DEPTH counts directory
/// nesting against `MAX_NAR_DEPTH`.
fn read_node(
    admission: &Alloc,
    input: &mut impl Read,
    path: &Path,
    created: &mut bool,
    depth: u32,
) -> io::Result<Option<Closed>> {
    if depth > MAX_NAR_DEPTH {
        return Err(invalid(
            admission,
            format_args!("NAR nested deeper than {MAX_NAR_DEPTH}"),
        ));
    }
    expect(admission, input, "(")?;
    expect(admission, input, "type")?;
    match read_framed(admission, input)?.as_slice() {
        b"regular" => {
            // Optional ["executable", ""] precedes "contents".
            let mut tok = read_framed(admission, input)?;
            let exec = tok == b"executable";
            if exec {
                if !read_framed(admission, input)?.is_empty() {
                    return Err(invalid(
                        admission,
                        format_args!("NAR 'executable' not followed by empty token"),
                    ));
                }
                tok = read_framed(admission, input)?;
            }
            if tok != b"contents" {
                return Err(invalid(
                    admission,
                    format_args!("expected NAR 'contents' token"),
                ));
            }
            let len = read_u64(input)?;
            let mut f = create_regular(path)?;
            *created = true;
            copy_n(input, &mut f, len)?;
            read_padding(admission, input, len)?;
            expect(admission, input, ")")?;
            // Only what NAR encodes: the executable bit (mode & 0o100).
            Ok(Some(Closed(f, if exec { 0o755 } else { 0o644 })))
        }
        b"symlink" => {
            expect(admission, input, "target")?;
            let target = read_framed(admission, input)?;
            // Same argument as an entry name's NUL: `symlink(2)` refuses both of these,
            // but only a check here says which archive and which field.
            if target.is_empty() || target.contains(&0) {
                return Err(invalid(
                    admission,
                    format_args!("unsafe NAR symlink target"),
                ));
            }
            std::os::unix::fs::symlink(OsStr::from_bytes(&target), path)?;
            *created = true;
            expect(admission, input, ")")?;
            Ok(None)
        }
        b"directory" => {
            // Its owner's alone until it is whole, as a file is.
            fs::DirBuilder::new().mode(0o700).create(path)?;
            *created = true;
            let mut prev: Option<Vec<u8>> = None;
            loop {
                match read_framed(admission, input)?.as_slice() {
                    b")" => {
                        let whole = fs::OpenOptions::new()
                            .read(true)
                            .custom_flags(O_NOFOLLOW | O_DIRECTORY)
                            .open(path)?;
                        return Ok(Some(Closed(whole, 0o755)));
                    }
                    b"entry" => {}
                    other => {
                        return Err(invalid(
                            admission,
                            format_args!("expected NAR 'entry' or ')', got {}", Shown(other)),
                        ))
                    }
                }
                expect(admission, input, "(")?;
                expect(admission, input, "name")?;
                let name = read_framed(admission, input)?;
                // Reject any name that could escape the directory.
                // NUL is rejected HERE rather than left to `CString`'s conversion deep in
                // `std`: it fails either way, but only this one names the archive.
                if name.is_empty()
                    || name == b"."
                    || name == b".."
                    || name.contains(&b'/')
                    || name.contains(&0)
                {
                    return Err(invalid(admission, format_args!("unsafe NAR entry name")));
                }
                // Strictly increasing, as the writer emits them and as Nix's reader
                // requires. Two entries of one name are two nodes at one path — the
                // second lands on whatever the first left there — and a NAR out of
                // order is not canonical, so it would re-serialize to different bytes
                // and a different hash than the one that admitted it.
                if let Some(p) = &prev {
                    if name.as_slice() <= p.as_slice() {
                        return Err(invalid(
                            admission,
                            format_args!(
                                "NAR entry names not strictly increasing: {} after {}",
                                Shown(&name),
                                Shown(p)
                            ),
                        ));
                    }
                }
                expect(admission, input, "node")?;
                let child = child(admission, path, OsStr::from_bytes(&name))?;
                // A child's own flag: this node's CREATED is already true, and what the
                // caller needs to know is whether PATH exists, not how much is under it.
                let mut child_created = false;
                let node = read_node(admission, input, &child, &mut child_created, depth + 1)?;
                expect(admission, input, ")")?;
                node.map_or(Ok(()), Closed::publish)?;
                prev = Some(name);
            }
        }
        other => Err(invalid(
            admission,
            format_args!("unknown NAR node type {}", Shown(other)),
        )),
    }
}

/// Remove PATH whatever it is, reporting what went wrong. `remove_dir_all` unlinks a stale
/// SYMLINK but returns `ENOTDIR` on a regular FILE, which is what a single-file NAR leaves
/// at its destination. An absent PATH is success: the caller wanted it gone.
pub fn remove_any(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(m) if m.is_dir() => fs::remove_dir_all(path),
        Ok(_) => fs::remove_file(path),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// The top-level node, plus the requirement that the stream END there. Trailing bytes are
/// the ordering check's own argument reached from the other side: an archive with anything
/// appended is not canonical, so it would not re-serialize to the bytes that arrived — and
/// the `nar-restore` CLI verifies no hash, so nothing else would notice.
fn read_top(
    admission: &Alloc,
    input: &mut impl Read,
    dest: &Path,
    created: &mut bool,
) -> io::Result<()> {
    let node = read_node(admission, input, dest, created, 0)?;
    let mut extra = [0u8; 1];
    if input.read(&mut extra)? != 0 {
        return Err(invalid(
            admission,
            format_args!("trailing bytes after the NAR's top-level node"),
        ));
    }
    node.map_or(Ok(()), Closed::publish)
}

/// Restore a NAR stream from INPUT onto DEST (which must not already exist). The inverse
/// of `write_nar`: `write_nar(.., p)` then `read_nar(.., q)` reconstructs the tree at `p`
/// under `q` (same contents, executable bits, symlink targets, directory structure).
///
/// A failure leaves NOTHING at DEST. That is the "never a partial tree" promise above, and
/// it belongs here rather than in each caller: entries created before the failing one are
/// reached by construction — an out-of-order or truncated archive fails part way through —
/// and until now only the consumer that remembered to clean up got it.
pub fn read_nar(input: &mut impl Read, dest: &Path) -> io::Result<()> {
    read_nar_in(&Alloc::UNLIMITED, input, dest)
}

/// `read_nar` within `admission`'s allowance.
pub fn read_nar_in(admission: &Alloc, input: &mut impl Read, dest: &Path) -> io::Result<()> {
    if read_framed(admission, input)? != b"nix-archive-1" {
        return Err(invalid(admission, format_args!("not a NAR (bad magic)")));
    }
    // Enforced rather than merely documented, so that a refusal is reported as one instead
    // of arriving as a bare EEXIST from whichever create happened to run first.
    if fs::symlink_metadata(dest).is_ok() {
        return Err(invalid(
            admission,
            format_args!("restore destination already exists: {}", dest.display()),
        ));
    }
    let mut created = false;
    match read_top(admission, input, dest, &mut created) {
        Ok(()) => Ok(()),
        // Gated on having CREATED dest, not on the error kind. Either side of that is a
        // way to be wrong: cleaning up unconditionally would delete a path this call never
        // made — the check above passed and something else won the race — while keying off
        // `AlreadyExists` would skip cleanup for a collision deeper in a tree that IS ours,
        // leaving the partial tree the doc above promises never to leave, at a destination
        // the refusal above then makes permanently unrestorable.
        Err(e) if !created => Err(e),
        // Both failures, td-init's mknod readback's rule: a cleanup that silently failed
        // would leave the caller believing DEST is clean and no diagnostic saying why every
        // later restore of it is refused.
        Err(e) => Err(match remove_any(dest) {
            Ok(()) => e,
            Err(c) => match allocation::format_in(
                admission,
                format_args!("{e}; and {} could not be removed: {c}", dest.display()),
            ) {
                Ok(text) => io::Error::new(e.kind(), text),
                Err(_) => e,
            },
        }),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)]

    use super::*;

    fn framed(s: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        write_framed(&mut v, s).unwrap();
        v
    }

    #[test]
    fn framing_pads_to_eight() {
        // 3 bytes -> 8-byte LE length + 3 bytes + 5 zeros.
        let v = framed(b"abc");
        assert_eq!(v.len(), 8 + 8);
        assert_eq!(&v[..8], &3u64.to_le_bytes());
        assert_eq!(&v[8..11], b"abc");
        assert_eq!(&v[11..], &[0u8; 5]);
        // Exact multiples take no padding; empty takes none.
        assert_eq!(framed(b"12345678").len(), 16);
        assert_eq!(framed(b"").len(), 8);
    }

    #[test]
    fn known_nar_of_single_file() {
        // NAR of a lone regular file "x" with contents "hi\n": the byte layout
        // is fully determined, so assert it token by token.
        let _dir_cleanup = crate::test_temp::TempDir::new("td-nar-test").unwrap();
        let dir = _dir_cleanup.join("fixture");
        fs::create_dir_all(&dir).unwrap();
        let f = dir.join("x");
        fs::write(&f, b"hi\n").unwrap();
        let mut got = Vec::new();
        write_nar(&mut got, &f).unwrap();
        let mut want = Vec::new();
        for t in ["nix-archive-1", "(", "type", "regular", "contents"] {
            want.extend(framed(t.as_bytes()));
        }
        want.extend(framed(b"hi\n"));
        want.extend(framed(b")"));
        assert_eq!(got, want);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Build a small but type-complete tree under DIR: a plain file, an executable
    /// file, a symlink, and a nested directory with its own file.
    fn build_tree(dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        fs::write(dir.join("a"), b"plain\n").unwrap();
        let run = dir.join("run");
        fs::write(&run, b"#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
        std::os::unix::fs::symlink("a", dir.join("lnk")).unwrap();
        let sub = dir.join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("nested"), b"deep\n").unwrap();
    }

    #[test]
    fn read_nar_round_trips_a_tree() {
        // write_nar(tree) -> read_nar -> the reconstruction re-serializes to the SAME
        // NAR. This is the durable inverse-property check: no Guix oracle in the room.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-rt").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        build_tree(&src);

        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();

        let dst = base.join("dst");
        read_nar(&mut nar.as_slice(), &dst).unwrap();

        let mut nar2 = Vec::new();
        write_nar(&mut nar2, &dst).unwrap();
        assert_eq!(nar, nar2, "restored tree did not re-serialize identically");

        // Durable behavioral legs the byte-compare also implies, asserted directly:
        assert_eq!(fs::read(dst.join("a")).unwrap(), b"plain\n");
        assert_eq!(fs::read(dst.join("sub").join("nested")).unwrap(), b"deep\n");
        assert_eq!(fs::read_link(dst.join("lnk")).unwrap(), Path::new("a"));
        let run_mode = fs::symlink_metadata(dst.join("run"))
            .unwrap()
            .permissions()
            .mode();
        assert!(run_mode & 0o100 != 0, "executable bit lost on restore");
        let a_mode = fs::symlink_metadata(dst.join("a"))
            .unwrap()
            .permissions()
            .mode();
        assert!(a_mode & 0o100 == 0, "plain file restored executable");

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_rejects_a_truncated_archive() {
        // A corrupted/short download must error, never restore a partial tree — so the
        // consumer can fall back to building. (Self-discrimination: the read is strict.)
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-trunc").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        build_tree(&src);
        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();
        nar.truncate(nar.len() - 24); // cut mid-stream

        let dst = base.join("dst");
        assert!(
            read_nar(&mut nar.as_slice(), &dst).is_err(),
            "read_nar accepted a truncated NAR"
        );
        assert!(
            fs::symlink_metadata(&dst).is_err(),
            "a truncated NAR left its partial tree at dest"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_rejects_bad_magic() {
        // A fully valid NAR whose ONLY defect is the magic token — so the magic check is
        // the only thing that can reject it (the body would otherwise restore fine).
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-magic").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("x"), b"hi\n").unwrap();
        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();
        // "nix-archive-1" sits at bytes [8..21]; flip the trailing '1' to '2'.
        assert_eq!(&nar[8..21], b"nix-archive-1");
        nar[20] = b'2';
        assert!(read_nar(&mut nar.as_slice(), &base.join("dst")).is_err());
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn directory_entries_are_sorted_by_byte() {
        // "B" (0x42) must sort before "a" (0x61) — codepoint order, not
        // case-insensitive collation.
        let _dir_cleanup = crate::test_temp::TempDir::new("td-nar-sort").unwrap();
        let dir = _dir_cleanup.join("fixture");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("a"), b"1").unwrap();
        fs::write(dir.join("B"), b"2").unwrap();
        let mut nar = Vec::new();
        write_nar(&mut nar, &dir).unwrap();
        // A framed 1-byte name is the byte plus 7 zeros of padding.
        let pos_b = nar
            .windows(8)
            .position(|w| w == b"B\0\0\0\0\0\0\0"[..].as_ref());
        let pos_a = nar
            .windows(8)
            .position(|w| w == b"a\0\0\0\0\0\0\0"[..].as_ref());
        assert!(pos_b.unwrap() < pos_a.unwrap());
        fs::remove_dir_all(&dir).unwrap();
    }

    // ---- hostile archives: hand-built, because write_nar cannot emit one ----
    // The writer sorts and de-duplicates by construction (read_dir yields each name
    // once), so every leg below has to lay the bytes out itself.

    fn node_regular(contents: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        for t in ["(", "type", "regular", "contents"] {
            v.extend(framed(t.as_bytes()));
        }
        v.extend(framed(contents));
        v.extend(framed(b")"));
        v
    }

    fn node_symlink(target: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        for t in ["(", "type", "symlink", "target"] {
            v.extend(framed(t.as_bytes()));
        }
        v.extend(framed(target));
        v.extend(framed(b")"));
        v
    }

    /// A whole NAR of a directory holding ENTRIES verbatim, in the order given.
    fn nar_of_dir(entries: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let mut v = framed(b"nix-archive-1");
        for t in ["(", "type", "directory"] {
            v.extend(framed(t.as_bytes()));
        }
        for (name, node) in entries {
            for t in ["entry", "(", "name"] {
                v.extend(framed(t.as_bytes()));
            }
            v.extend(framed(name));
            v.extend(framed(b"node"));
            v.extend(node.clone());
            v.extend(framed(b")"));
        }
        v.extend(framed(b")"));
        v
    }

    #[test]
    fn read_nar_refuses_to_write_through_a_symlink_entry() {
        // Two entries of ONE name, symlink first: a create that follows the link writes
        // the second entry's contents wherever the first one points — outside dest, with
        // Ok(()) returned and nothing under dest to show for it.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-dup").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let outside = base.join("outside");
        fs::write(&outside, b"original\n").unwrap();

        let target = outside.as_os_str().as_encoded_bytes().to_vec();
        let nar = nar_of_dir(&[
            (b"x", node_symlink(&target)),
            (b"x", node_regular(b"pwned\n")),
        ]);
        let dst = base.join("dst");
        let r = read_nar(&mut nar.as_slice(), &dst);
        assert!(r.is_err(), "read_nar accepted two entries of one name");
        assert_eq!(
            fs::read(&outside).unwrap(),
            b"original\n",
            "read_nar wrote through a symlink entry, outside dest"
        );
        // The failure lands AFTER the first entry was created, so this is where the
        // "never a partial tree" promise is tested: the hostile symlink must not survive
        // as residue for a retry or a fallback to meet.
        assert!(
            fs::symlink_metadata(&dst).is_err(),
            "a rejected NAR left its partial tree at dest"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_requires_strictly_increasing_entry_names() {
        // Both legs are well-formed archives whose ONLY defect is entry ORDER, so the
        // ordering check is the only thing that can reject them. Equal names are the
        // symlink case above with the follow closed; descending names are the same
        // archive re-ordered, and a NAR is canonical or it is not one.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-order").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        for (leg, entries) in [
            (
                "descending",
                vec![
                    (&b"b"[..], node_regular(b"2")),
                    (&b"a"[..], node_regular(b"1")),
                ],
            ),
            (
                "equal",
                vec![
                    (&b"a"[..], node_regular(b"1")),
                    (&b"a"[..], node_regular(b"2")),
                ],
            ),
        ] {
            let dst = base.join(leg);
            assert!(
                read_nar(&mut nar_of_dir(&entries).as_slice(), &dst).is_err(),
                "read_nar accepted {leg} entry names"
            );
            assert!(
                fs::symlink_metadata(&dst).is_err(),
                "{leg}: a rejected NAR left its partial tree at dest"
            );
        }
        // The same entries in increasing order are accepted — so the leg above rejects
        // the ORDER and not the archive.
        let ok = nar_of_dir(&[
            (&b"a"[..], node_regular(b"1")),
            (&b"b"[..], node_regular(b"2")),
        ]);
        let dst = base.join("sorted");
        read_nar(&mut ok.as_slice(), &dst).unwrap();
        assert_eq!(fs::read(dst.join("b")).unwrap(), b"2");
        fs::remove_dir_all(&base).unwrap();
    }

    /// `ELOOP` on Linux/x86-64 (asm-generic `errno.h`), spelled out for `O_NOFOLLOW`'s own
    /// reason: the assertion below turns entirely on this number, and an errno the open can
    /// return anyway (ENOENT, EACCES) would pass while proving nothing about the flag.
    const ELOOP: i32 = 40;

    #[test]
    fn create_regular_refuses_an_existing_path_rather_than_writing_through_it() {
        // The create-side belt on its own. The ordering check rejects a duplicate-name
        // archive BEFORE the second create is reached, so no archive-level test can pin
        // this — and the case it exists for is a path planted between the check and the
        // create, at any depth, which no archive controls either.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-create").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let outside = base.join("outside");
        fs::write(&outside, b"original\n").unwrap();

        let link = base.join("link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(create_regular(&link).is_err(), "created through a symlink");
        assert_eq!(
            fs::read(&outside).unwrap(),
            b"original\n",
            "wrote through a symlink"
        );

        let file = base.join("file");
        fs::write(&file, b"mine\n").unwrap();
        assert!(
            create_regular(&file).is_err(),
            "created over an existing file"
        );
        assert_eq!(
            fs::read(&file).unwrap(),
            b"mine\n",
            "truncated an existing file"
        );

        // And it does create where nothing is, so the refusals above are the belt rather
        // than the call being broken.
        create_regular(&base.join("fresh")).unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn nofollow_is_the_value_the_kernel_reads_as_o_nofollow() {
        // Pins the hand-spelled constant BEHAVIORALLY (the engine is libc-free, so there
        // is no header to agree with). Without `create_new` the flag is the only thing
        // that can refuse a symlink, so ELOOP is what says the kernel read it as
        // O_NOFOLLOW rather than as an ignored bit.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-nofollow").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let target = base.join("target");
        fs::write(&target, b"t").unwrap();
        let link = base.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let e = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .custom_flags(O_NOFOLLOW)
            .open(&link)
            .expect_err("O_NOFOLLOW did not refuse a symlink");
        assert_eq!(e.raw_os_error(), Some(ELOOP), "expected ELOOP, got {e:?}");
        // Without the flag the same open follows the link — so the leg above is the flag
        // and not something about the path.
        fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .open(&link)
            .unwrap();
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_rejects_an_entry_name_holding_a_nul() {
        // Reachable: a name is arbitrary framed bytes. It fails either way (std's CString
        // conversion refuses it), but the reader's own diagnostic is what names the cause.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-nul").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let nar = nar_of_dir(&[(&b"a\0b"[..], node_regular(b"1"))]);
        let e = read_nar(&mut nar.as_slice(), &base.join("dst"))
            .expect_err("read_nar accepted a NUL in an entry name");
        assert_eq!(e.kind(), io::ErrorKind::InvalidData);
        assert!(e.to_string().contains("unsafe NAR entry name"), "{e}");
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_rejects_trailing_bytes_after_the_top_node() {
        // A complete, otherwise valid archive with data appended: not canonical, so it
        // would not re-serialize to the bytes it arrived as — and the CLI checks no hash,
        // so this is the only thing that would notice.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-trail").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        build_tree(&src);
        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();
        nar.extend_from_slice(b"\0\0\0\0\0\0\0\0");

        let dst = base.join("dst");
        assert!(
            read_nar(&mut nar.as_slice(), &dst).is_err(),
            "read_nar accepted trailing bytes"
        );
        assert!(
            fs::symlink_metadata(&dst).is_err(),
            "a rejected NAR left its tree at dest"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_rejects_a_directory_nested_past_the_depth_cap() {
        // The bound is stated rather than inherited from PATH_MAX, so it is reachable with
        // one-byte names and a few KiB of archive.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-deep").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        // Innermost first: a directory node wrapping N-1 more of itself.
        let levels = MAX_NAR_DEPTH as usize + 2;
        let mut node = Vec::new();
        for t in ["(", "type", "directory", ")"] {
            node.extend(framed(t.as_bytes()));
        }
        for _ in 0..levels {
            let mut outer = Vec::new();
            for t in ["(", "type", "directory", "entry", "(", "name"] {
                outer.extend(framed(t.as_bytes()));
            }
            outer.extend(framed(b"d"));
            outer.extend(framed(b"node"));
            outer.extend(node);
            for t in [")", ")"] {
                outer.extend(framed(t.as_bytes()));
            }
            node = outer;
        }
        let mut nar = framed(b"nix-archive-1");
        nar.extend(node);

        let dst = base.join("dst");
        let e =
            read_nar(&mut nar.as_slice(), &dst).expect_err("read_nar accepted unbounded nesting");
        assert!(e.to_string().contains("nested deeper than"), "{e}");
        assert!(
            fs::symlink_metadata(&dst).is_err(),
            "a rejected NAR left its tree at dest"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_rejects_a_symlink_target_that_is_empty_or_holds_a_nul() {
        // The field whose archive bytes reach a syscall least filtered. Both fail at
        // `symlink(2)` anyway; what the check buys is a diagnostic naming the archive.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-tgt").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        for (leg, target) in [("empty", &b""[..]), ("nul", &b"a\0b"[..])] {
            let mut nar = framed(b"nix-archive-1");
            nar.extend(node_symlink(target));
            let e = read_nar(&mut nar.as_slice(), &base.join(leg))
                .expect_err("read_nar accepted a bad symlink target")
                .to_string();
            assert!(e.contains("unsafe NAR symlink target"), "{leg}: {e}");
        }
        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn read_nar_refuses_a_dest_that_already_exists() {
        // dest is documented as "must not already exist" and nothing enforced it: a
        // top-level regular node created through an existing symlink is the same
        // arbitrary write, reached from the nar-restore CLI's own argv.
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-dest").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let outside = base.join("outside");
        fs::write(&outside, b"original\n").unwrap();
        let dst = base.join("dst");
        std::os::unix::fs::symlink(&outside, &dst).unwrap();

        let mut nar = framed(b"nix-archive-1");
        nar.extend(node_regular(b"pwned\n"));
        assert!(
            read_nar(&mut nar.as_slice(), &dst).is_err(),
            "read_nar accepted an existing dest"
        );
        assert_eq!(
            fs::read(&outside).unwrap(),
            b"original\n",
            "read_nar wrote through a symlink at dest"
        );
        // The converse of the cleanup: a destination read_nar REFUSED is not its to
        // remove. Deleting on the way out of this arm would turn a refusal into the
        // destructive act the refusal exists to prevent.
        assert!(
            fs::symlink_metadata(&dst).is_ok(),
            "read_nar deleted a pre-existing dest it had refused"
        );
        fs::remove_dir_all(&base).unwrap();
    }

    fn mode(path: &Path) -> u32 {
        fs::symlink_metadata(path).unwrap().permissions().mode() & 0o7777
    }

    #[test]
    fn restored_modes_are_exact_whatever_the_umask() {
        // The umask is the process's, so each one gets this test in a process of its own.
        const CHILD: &str = "TD_NAR_UMASK_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let (_, test) = concat!(
                module_path!(),
                "::restored_modes_are_exact_whatever_the_umask"
            )
            .split_once("::")
            .unwrap();
            for umask in ["000", "077"] {
                let output = std::process::Command::new("/bin/sh")
                    .args(["-c", "umask \"$1\" && exec \"$2\" --exact \"$3\"", "sh"])
                    .arg(umask)
                    .arg(std::env::current_exe().unwrap())
                    .arg(test)
                    .env(CHILD, umask)
                    .output()
                    .unwrap();
                let said = String::from_utf8_lossy(&output.stdout);
                assert!(
                    output.status.success() && said.contains("1 passed"),
                    "umask {umask}: {said}"
                );
            }
            return;
        }
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-mode").unwrap();
        let base = _base_cleanup.join("fixture");
        let src = base.join("src");
        build_tree(&src);
        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();
        let dst = base.join("dst");
        read_nar(&mut nar.as_slice(), &dst).unwrap();
        for (name, expected) in [
            ("", 0o755),
            ("sub", 0o755),
            ("run", 0o755),
            ("a", 0o644),
            ("sub/nested", 0o644),
        ] {
            assert_eq!(mode(&dst.join(name)), expected, "{name:?}");
        }
        create_regular(&base.join("fresh")).unwrap();
        assert_eq!(mode(&base.join("fresh")), 0o600);
    }

    #[test]
    fn a_refused_reservation_is_an_error_that_leaves_nothing() {
        let _base_cleanup = crate::test_temp::TempDir::new("td-nar-alloc").unwrap();
        let base = _base_cleanup.join("fixture");
        let src = base.join("src");
        build_tree(&src);
        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();

        let step = |run: &mut dyn FnMut(&Alloc) -> io::Result<()>| {
            (0..500)
                .find(|attempts| match run(&Alloc::new(*attempts)) {
                    Ok(()) => true,
                    Err(e) => {
                        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory, "{attempts}: {e}");
                        false
                    }
                })
                .unwrap()
        };
        let mut again = Vec::new();
        assert!(
            step(&mut |admission| {
                again.clear();
                write_nar_in(admission, &mut again, &src)
            }) > 0
        );
        assert_eq!(again, nar);
        let dst = base.join("dst");
        assert!(
            step(&mut |admission| {
                let read = read_nar_in(admission, &mut nar.as_slice(), &dst);
                assert_eq!(read.is_ok(), fs::symlink_metadata(&dst).is_ok());
                read
            }) > 0
        );
        // A diagnostic is a reservation too, and one entry's path is one.
        let e = read_nar_in(&Alloc::new(1), &mut framed(b"no archive").as_slice(), &src)
            .expect_err("read_nar_in accepted bad magic");
        assert_eq!(e.kind(), io::ErrorKind::OutOfMemory);
        assert_eq!(
            child(&Alloc::new(1), Path::new("/a"), OsStr::new("b")).unwrap(),
            Path::new("/a/b")
        );
    }

    #[test]
    fn o_directory_is_the_value_the_kernel_reads_as_o_directory() {
        const ENOTDIR: i32 = 20;
        let base = crate::test_temp::TempDir::new("td-nar-directory").unwrap();
        let file = base.path().join("file");
        fs::write(&file, b"f").unwrap();
        let open = |flags| {
            fs::OpenOptions::new()
                .read(true)
                .custom_flags(flags)
                .open(&file)
        };
        let e = open(O_DIRECTORY).expect_err("O_DIRECTORY opened a file");
        assert_eq!(e.raw_os_error(), Some(ENOTDIR), "{e:?}");
        open(0).unwrap();
    }

    /// Reads an archive and looks at what it is unpacked to on the way:
    /// each path is its owner's alone while more than so much is unread.
    struct Watched<'a> {
        nar: &'a [u8],
        paths: &'a [(std::path::PathBuf, usize)],
        seen: usize,
        ended: bool,
    }

    impl Read for Watched<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let left = self.nar.len() + usize::from(!self.ended);
            self.ended = self.nar.is_empty();
            for (path, until) in self.paths {
                if left > *until && path.exists() {
                    assert_eq!(mode(path) & 0o077, 0, "{} is open early", path.display());
                    self.seen += 1;
                }
            }
            self.nar.read(buf)
        }
    }

    #[test]
    fn a_node_is_its_owners_alone_until_what_follows_it_is_read() {
        let base = crate::test_temp::TempDir::new("td-nar-early").unwrap();
        let src = base.path().join("src");
        build_tree(&src);
        let mut nar = Vec::new();
        write_nar(&mut nar, &src).unwrap();
        let dst = base.path().join("dst");
        // After `sub`'s entry comes only the `)` of `dst`, 16 bytes, and
        // after that the archive's end.
        let paths = [(dst.clone(), 0), (dst.join("sub"), 17)];
        let mut watched = Watched {
            nar: &nar,
            paths: &paths,
            seen: 0,
            ended: false,
        };
        read_nar(&mut watched, &dst).unwrap();
        assert!(watched.ended && watched.seen > 2);
        assert_eq!((mode(&dst), mode(&dst.join("sub"))), (0o755, 0o755));

        let mut nar = Vec::new();
        write_nar(&mut nar, &src.join("run")).unwrap();
        let file = base.path().join("file");
        let mut watched = Watched {
            nar: &nar,
            paths: &[(file.clone(), 0)],
            seen: 0,
            ended: false,
        };
        read_nar(&mut watched, &file).unwrap();
        assert!(watched.ended && watched.seen > 2);
        assert_eq!(mode(&file), 0o755);
    }

    /// Counts what it is given.
    struct Counted(u64);

    impl Write for Counted {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0 += buf.len() as u64;
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// What was a regular file when it was inspected is not read once it is
    /// a link, and one that grows is not read to its end.
    #[test]
    fn a_file_that_changed_since_it_was_inspected_is_not_streamed() {
        let base = crate::test_temp::TempDir::new("td-nar-change").unwrap();
        let file = base.path().join("file");
        fs::write(&file, b"four").unwrap();
        fs::File::options()
            .write(true)
            .open(&file)
            .unwrap()
            .set_len(64 << 20)
            .unwrap();
        let link = base.path().join("link");
        std::os::unix::fs::symlink(&file, &link).unwrap();
        for (path, len, said) in [
            (&file, 4, "changed"),
            (&link, 64 << 20, "symbolic link"),
            (&base.path().to_path_buf(), 4, "changed"),
        ] {
            let mut out = Counted(0);
            let error = write_contents(&Alloc::UNLIMITED, &mut out, path, len).unwrap_err();
            assert!(error.to_string().contains(said), "{error}");
            assert!(out.0 < 1 << 20, "{} bytes", out.0);
        }
    }
}
