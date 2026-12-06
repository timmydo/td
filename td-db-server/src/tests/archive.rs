//! The archive's files (DESIGN.md §17) in process: the budgets reading
//! and pruning one take, an upload's copy, and the temporaries a crash
//! leaves.

use crate::archive::{
    listed, read_header, remove_temporaries, write_header, At, Tee, LINKS_MAX, PRUNE_BUDGET,
    READ_BUDGET, SEGMENTS_MAX,
};
use crate::file::FileError;
use td_alloc::{Budget, BudgetVec};
use td_db::archive::{blob_name, ArchiveHeader, Place};
use td_db::blob::CHUNK;
use td_db::log::MAX_ENTRY;
use td_db::superblock::LogPos;
use td_primitives::sha::{Digest, Sha256};

/// Recovery's buffers taken, as `replay` takes them, the listing holds
/// its most, `SEGMENTS_MAX`, within `READ_BUDGET`, its growth's old
/// storage charged beside the new; one more is refused as too many,
/// not as memory. A prune's links take theirs beside, within
/// `PRUNE_BUDGET`.
#[test]
fn the_budgets_hold_the_most_segments_and_links() {
    for (limit, links) in [(READ_BUDGET, 0), (PRUNE_BUDGET, LINKS_MAX)] {
        let budget = Budget::new(limit).unwrap();
        let _buf = BudgetVec::filled(&budget, MAX_ENTRY, 0u8).unwrap();
        let _chunk = BudgetVec::filled(&budget, CHUNK as usize, 0u8).unwrap();
        let mut list = BudgetVec::new(&budget).unwrap();
        for lsn in 0..SEGMENTS_MAX as u64 {
            let r = listed(&mut list, lsn * 4096);
            assert!(r.is_ok(), "segment {lsn}: {:?}", r.err());
        }
        assert!(matches!(
            listed(&mut list, 1),
            Err(FileError::Archive("more than 1048576 segments"))
        ));
        let mut ids: BudgetVec<[u8; 32]> = BudgetVec::new(&budget).unwrap();
        for i in 0..links as u64 {
            let mut id = [0u8; 32];
            id[..8].copy_from_slice(&i.to_le_bytes());
            assert!(ids.try_push(id).is_ok(), "link {i}");
        }
    }
}

fn private() -> td_fs::TempDir {
    use std::os::unix::fs::PermissionsExt;
    let d = td_fs::TempDir::new("td-db-archive").unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    d
}

fn names(dir: &std::path::Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

/// An upload's copy is `upload-SLOT.tmp` until it is finished, then the
/// blob's name, whole; one dropped unfinished leaves nothing; one
/// finished over a damaged copy, of another length or the same, replaces
/// it, and over a whole one keeps it, the same inode, so a reader beside
/// the server is never refused for the copy changing.
#[test]
fn an_uploads_copy_is_its_blob_once_finished_and_nothing_else() {
    let _serial = super::hooks();
    let d = private();
    let dir = At::of(d.path(), b"", b"").unwrap();
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 253) as u8).collect();
    let id: [u8; 32] = Sha256::digest(&data);
    let name = String::from_utf8(blob_name(&id).to_vec()).unwrap();
    // A stale copy under the name: replaced.
    std::fs::write(d.path().join(&name), b"stale").unwrap();
    let mut t = Tee::begin(&dir, 3).unwrap();
    assert_eq!(names(d.path()), vec![name.clone(), "upload-3.tmp".into()]);
    for part in data.chunks(65536) {
        t.write(part).unwrap();
    }
    t.finish(&id).unwrap();
    assert_eq!(names(d.path()), vec![name.clone()]);
    assert_eq!(std::fs::read(d.path().join(&name)).unwrap(), data);
    use std::os::unix::fs::MetadataExt;
    let ino = || std::fs::metadata(d.path().join(&name)).unwrap().ino();
    let upload = |slot: usize| {
        let mut t = Tee::begin(&dir, slot).unwrap();
        for part in data.chunks(65536) {
            t.write(part).unwrap();
        }
        t.finish(&id).unwrap();
        assert_eq!(names(d.path()), vec![name.clone()]);
        assert_eq!(std::fs::read(d.path().join(&name)).unwrap(), data);
    };
    // Whole: the same inode, again and again, each upload syncing the
    // directory before its ticket, as an earlier one's sync may have
    // failed or not be done.
    let was = ino();
    for slot in [4, 5] {
        crate::archive::LAST_SYNCED.with(|s| s.set(None));
        upload(slot);
        let last = crate::archive::LAST_SYNCED.with(|s| s.get());
        assert_eq!(last.map(|l| l.path() == d.path()), Some(true));
    }
    assert_eq!(ino(), was);
    // Damaged at the same length: replaced.
    let mut bad = data.clone();
    bad[1000] ^= 1;
    std::fs::write(d.path().join(&name), &bad).unwrap();
    upload(6);
    // Dropped unfinished: its temporary goes.
    let mut t = Tee::begin(&dir, 7).unwrap();
    t.write(b"part").unwrap();
    drop(t);
    assert_eq!(names(d.path()), vec![name]);
}

/// The temporaries a crash leaves, and only they, are removed: the
/// segment's, the header's and the uploads'. Another name, even one
/// that looks like an upload's, stays.
#[test]
fn a_crash_leaves_temporaries_the_next_start_removes() {
    let d = private();
    let h = ArchiveHeader {
        store_id: [1; 16],
        store_epoch: [2; 16],
        start: Place {
            pos: LogPos {
                lsn: 8192,
                seq: 3,
                chain: Default::default(),
            },
            now_ms: 7,
        },
    };
    write_header(d.path(), &h).unwrap();
    for n in [
        "seg.tmp",
        "archive.tmp",
        "upload-0.tmp",
        "upload-15.tmp",
        "upload-x.tmp",
        "upload-.tmp",
        "other",
    ] {
        std::fs::write(d.path().join(n), b"partial").unwrap();
    }
    // A header being replaced when the crash came: the old one reads.
    assert_eq!(read_header(d.path()).unwrap(), h);
    remove_temporaries(d.path()).unwrap();
    assert_eq!(
        names(d.path()),
        vec!["archive", "other", "upload-.tmp", "upload-x.tmp"]
    );
    // A header replaced over a temporary a crash left.
    std::fs::write(d.path().join("archive.tmp"), b"partial").unwrap();
    let moved = ArchiveHeader {
        start: Place {
            pos: LogPos {
                lsn: 16384,
                ..h.start.pos
            },
            ..h.start
        },
        ..h
    };
    write_header(d.path(), &moved).unwrap();
    assert_eq!(read_header(d.path()).unwrap(), moved);
    assert!(!d.path().join("archive.tmp").exists());
}

/// A copy whose publication fails, here at the rename (a directory has
/// the blob's name), and a header whose rename fails (a directory has
/// the header's name), leave no temporary: nothing a crash would not.
#[test]
fn a_failed_publication_leaves_no_temporary() {
    let _serial = super::hooks();
    let d = private();
    let dir = At::of(d.path(), b"", b"").unwrap();
    let data = b"some bytes";
    let id: [u8; 32] = Sha256::digest(data);
    let name = String::from_utf8(blob_name(&id).to_vec()).unwrap();
    std::fs::create_dir(d.path().join(&name)).unwrap();
    std::fs::write(d.path().join(&name).join("x"), b"x").unwrap();
    let mut t = Tee::begin(&dir, 2).unwrap();
    t.write(data).unwrap();
    assert!(t.finish(&id).is_err());
    assert_eq!(names(d.path()), vec![name.clone()]);
    std::fs::create_dir(d.path().join("archive")).unwrap();
    std::fs::write(d.path().join("archive").join("x"), b"x").unwrap();
    let h = ArchiveHeader {
        store_id: [1; 16],
        store_epoch: [2; 16],
        start: Place::default(),
    };
    assert!(write_header(d.path(), &h).is_err());
    assert_eq!(names(d.path()), vec!["archive".to_string(), name]);
}

/// A segment's first and last sectors alone place its end: a seal that
/// does not end its header's segment, by length, commits or clock, is
/// refused where the archiver and a prune take up an archive's end.
#[test]
fn a_seal_must_end_its_segment() {
    use crate::archive::segment_ends;
    use td_db::archive::{Header, Seal, SECTOR};
    let d = private();
    let first = Place {
        pos: LogPos {
            lsn: 8192,
            seq: 10,
            chain: Default::default(),
        },
        now_ms: 500,
    };
    let head = Header {
        store_id: [1; 16],
        store_epoch: [2; 16],
        first,
    };
    let mut hb = [0u8; SECTOR];
    head.encode(&mut hb);
    let sum = td_db::checksum::H128(hb[..16].try_into().unwrap());
    let good = Seal {
        end: Place {
            pos: LogPos {
                lsn: 8192 + 3 * 4096,
                seq: 12,
                chain: Default::default(),
            },
            now_ms: 600,
        },
        entries: 2,
        header: sum,
    };
    let write = |seal: &Seal| {
        let mut b = hb.to_vec();
        b.extend_from_slice(&[0u8; 3 * 4096]);
        let mut sb = [0u8; SECTOR];
        seal.encode(&mut sb);
        b.extend_from_slice(&sb);
        let p = d.path().join("seg");
        std::fs::write(&p, b).unwrap();
        segment_ends(&p)
    };
    assert_eq!(write(&good).unwrap().seal, good);
    let mut longer = good;
    longer.end.pos.lsn += 4096;
    let mut behind = good;
    behind.end.now_ms = 499;
    let mut few = good;
    few.end.pos.seq = 11;
    for bad in [longer, behind, few] {
        assert!(write(&bad).is_err(), "{bad:?}");
    }
}

/// The cache's own limits, its frames or its table full, are what a
/// larger cache lifts; nothing else is.
#[test]
fn recovery_grows_the_cache_for_its_frames_and_its_table() {
    use crate::file::needs_cache;
    use td_db::error::{Error, BUSY_CACHE, BUSY_CACHE_TABLE, BUSY_LOG_FULL};
    assert!(needs_cache(&Error::Busy(BUSY_CACHE)));
    assert!(needs_cache(&Error::Busy(BUSY_CACHE_TABLE)));
    assert!(!needs_cache(&Error::Busy(BUSY_LOG_FULL)));
    assert!(!needs_cache(&Error::Space));
}

/// An archive directory is named by a plain path: an empty one, the
/// root, a NUL, or an empty, `.` or `..` component is refused, so a
/// trailing slash cannot make `lstat` follow a link to a directory; no
/// name is ever made in the root; and the configured directory must be
/// private, a 0755 one refused.
#[test]
fn an_archive_directory_is_a_plain_private_path() {
    use crate::archive::{check_epoch_dir, check_parent, plain_path};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    for ok in ["/a", "/a/b", "a", "a/b"] {
        assert!(plain_path(Path::new(ok)), "{ok}");
    }
    for bad in [
        "", "/", "//", "/a/", "/a//b", "a/", "/a/./b", "/a/..", "/a\0b",
    ] {
        assert!(!plain_path(Path::new(bad)), "{bad:?}");
        assert!(At::of(Path::new(bad), b"archive", b"").is_none(), "{bad:?}");
    }
    assert_eq!(
        At::of(Path::new("/a"), b"", b"").unwrap().path(),
        Path::new("/a")
    );
    // `DIR` as a configuration names it: absolute, plain, at most
    // 512 bytes; under the longest, a blob's name fits.
    use crate::archive::{blob_at, epoch_dir, parent_path};
    use std::os::unix::ffi::OsStrExt;
    let mut long = [b'a'; crate::config::DIR_MAX + 1];
    long[0] = b'/';
    let longest = Path::new(std::ffi::OsStr::from_bytes(&long[..long.len() - 1]));
    assert!(parent_path(longest));
    assert!(!parent_path(Path::new(std::ffi::OsStr::from_bytes(&long))));
    for bad in ["a", "a/b", "/a/", ""] {
        assert!(!parent_path(Path::new(bad)), "{bad:?}");
    }
    let e = epoch_dir(longest, &[0xff; 16], &[0xff; 16]).unwrap();
    assert!(blob_at(e.path(), &[0xff; 32]).is_ok());
    let d = private();
    let real = d.path().join("real");
    td_fs::private_dir(&real).unwrap();
    let link = d.path().join("link");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut slashed = link.as_os_str().to_owned();
    slashed.push("/");
    let slashed = Path::new(&slashed);
    // Followed, the link with its slash is a private directory.
    assert!(std::fs::symlink_metadata(slashed).unwrap().is_dir());
    assert!(check_parent(&real).is_ok());
    assert!(check_epoch_dir(&real).is_ok());
    for refused in [&link, slashed, Path::new("")] {
        assert!(check_parent(refused).is_err(), "{refused:?}");
        assert!(check_epoch_dir(refused).is_err(), "{refused:?}");
    }
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(check_parent(&real).is_err());
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
}

/// `remove_own` removes only a regular file of this user's and says
/// whether it did; a name it cannot look at, other than one missing, is
/// an error rather than a file not there.
#[test]
fn remove_own_reports_what_keeps_it_from_looking() {
    use crate::archive::remove_own;
    let d = private();
    let f = d.path().join("f");
    std::fs::write(&f, b"x").unwrap();
    let r = remove_own(&f.join("x"));
    assert!(matches!(r, Err(FileError::Io(..))), "{r:?}");
    assert!(!remove_own(&d.path().join("missing")).unwrap());
    std::fs::create_dir(d.path().join("dir")).unwrap();
    assert!(!remove_own(&d.path().join("dir")).unwrap());
    assert!(remove_own(&f).unwrap());
    assert!(!f.exists());
}

/// The history's lock is made only when missing, 0600, and opened as it
/// is when there; held shared it refuses one alone. A symlink or a
/// directory under its name is not a file of this user's; one this user
/// cannot open is an I/O error, said as one.
#[test]
fn the_history_lock_is_a_file_of_this_users() {
    use crate::archive::lock_history;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let d = private();
    let p = d.path().join("prune.lock");
    let held = lock_history(d.path(), true, "busy").unwrap();
    let m = std::fs::symlink_metadata(&p).unwrap();
    assert!(m.file_type().is_file());
    assert_eq!(m.mode() & 0o7777, 0o600);
    let r = lock_history(d.path(), false, "busy");
    assert!(matches!(r, Err(FileError::Archive("busy"))), "{r:?}");
    let shared = lock_history(d.path(), true, "busy").unwrap();
    drop((held, shared));
    // Its bytes do not matter: it is opened as it is, not truncated.
    std::fs::write(&p, b"left").unwrap();
    drop(lock_history(d.path(), false, "busy").unwrap());
    assert_eq!(std::fs::read(&p).unwrap(), b"left");
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o000)).unwrap();
    let r = lock_history(d.path(), true, "busy");
    assert!(
        matches!(&r, Err(FileError::Io(_, e)) if e.kind() == std::io::ErrorKind::PermissionDenied),
        "{r:?}"
    );
    std::fs::remove_file(&p).unwrap();
    std::os::unix::fs::symlink("elsewhere", &p).unwrap();
    let not_own = "the archive's prune.lock is not a file of this user's";
    let r = lock_history(d.path(), true, "busy");
    assert!(
        matches!(r, Err(FileError::Archive(m)) if m == not_own),
        "{r:?}"
    );
    std::fs::remove_file(&p).unwrap();
    std::fs::create_dir(&p).unwrap();
    let r = lock_history(d.path(), true, "busy");
    assert!(
        matches!(r, Err(FileError::Archive(m)) if m == not_own),
        "{r:?}"
    );
}

/// A prune's look for the `running` mark, and a recovery's for a header
/// in the directory it is given, say a failure other than absence as
/// the I/O error it is, not as nothing there: here a private directory
/// they may read but not search.
#[test]
fn a_failure_to_look_is_not_absence() {
    use std::os::unix::fs::PermissionsExt;
    let d = private();
    let mode = |m: u32| {
        std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(m)).unwrap();
    };
    mode(0o600);
    let pruned =
        crate::archive::prune_archive(d.path(), std::path::Path::new("/nonexistent"), &mut |_| {
            true
        })
        .map(|_| ());
    let found = crate::recover::archive_of(d.path(), &[1; 16], &[2; 16]).map(|_| ());
    mode(0o700);
    let denied = |r: &Result<_, FileError>, what: &str| {
        matches!(r, Err(FileError::Io(w, e))
            if *w == what && e.kind() == std::io::ErrorKind::PermissionDenied)
    };
    assert!(
        denied(&pruned, "look at the archive's running mark"),
        "{pruned:?}"
    );
    assert!(denied(&found, "look at the archive's header"), "{found:?}");
}

/// A blob id unlike any other in a test.
fn id(n: u8) -> [u8; 32] {
    [n; 32]
}

/// The links a prune keeps, at a limit of three: a duplicate of an id
/// held is never refused, before the limit or at it, and is found
/// without sorting again; only a fourth distinct id is refused.
#[test]
fn a_prunes_links_refuse_only_a_new_id_past_the_limit() {
    use crate::archive::Links;
    let budget = Budget::new(1 << 16).unwrap();
    let mut l = Links::new(&budget, 3).unwrap();
    for n in [1, 1, 1] {
        l.add(&id(n)).unwrap();
    }
    assert_eq!(l.counts(), (3, 0));
    // Full of one id: settled to it, the next takes its place.
    l.add(&id(2)).unwrap();
    assert_eq!(l.counts(), (2, 1));
    l.add(&id(3)).unwrap();
    assert_eq!(l.counts(), (3, 1));
    // A duplicate at the limit, of an id not sorted yet: sorted once.
    l.add(&id(3)).unwrap();
    assert_eq!(l.counts(), (3, 2));
    // Every duplicate after is found in the sorted ids, unsorted again.
    for _ in 0..100 {
        for n in [1, 2, 3] {
            l.add(&id(n)).unwrap();
        }
    }
    assert_eq!(l.counts(), (3, 2));
    assert!(matches!(
        l.add(&id(4)),
        Err(FileError::Archive("more than 1048576 blobs linked"))
    ));
    l.add(&id(2)).unwrap();
    assert_eq!(l.counts(), (3, 2));
    l.settle();
    assert!(l.holds(&id(1)) && l.holds(&id(2)) && l.holds(&id(3)));
    assert!(!l.holds(&id(4)));
}

/// The one check of a backup's place that a prune and a recovery make.
mod place {
    use crate::archive::PlaceCheck;
    use td_db::archive::{ArchiveHeader, Header, Place};
    use td_db::checksum::H128;
    use td_db::log::EntryHeader;
    use td_db::superblock::LogPos;

    const START: u64 = 1 << 20;

    fn sum(n: u8) -> H128 {
        H128([n; 16])
    }

    /// The archive's start: commit 10, chain 1, clock 100.
    fn start() -> Place {
        Place {
            pos: LogPos {
                lsn: START,
                seq: 10,
                chain: sum(1),
            },
            now_ms: 100,
        }
    }

    fn archive() -> ArchiveHeader {
        ArchiveHeader {
            store_id: [1; 16],
            store_epoch: [2; 16],
            start: start(),
        }
    }

    /// The `n`th entry from the start, `n` from 1: one commit each,
    /// commit 10 + n, chain n + 1, clock 100 + 10n.
    fn entry(n: u8) -> EntryHeader {
        let mut e = EntryHeader {
            checksum: sum(n + 1),
            lsn: START,
            prev: sum(n),
            store_epoch: [2; 16],
            first_seq: 10 + u64::from(n),
            count: 1,
            len: 100,
            now_ms: 100 + 10 * i64::from(n),
        };
        e.lsn = START + u64::from(n - 1) * e.size64();
        e
    }

    /// The place where entry `n` ends (the start at 0), at clock `ms`.
    fn after(n: u8, ms: i64) -> (LogPos, i64) {
        let pos = match n {
            0 => start().pos,
            n => {
                let e = entry(n);
                LogPos {
                    lsn: e.lsn + e.size64(),
                    seq: e.last_seq(),
                    chain: e.checksum,
                }
            }
        };
        (pos, ms)
    }

    /// A segment that begins where entry `n` ends, clock `ms` there.
    fn segment(n: u8, ms: i64) -> Header {
        Header {
            store_id: [1; 16],
            store_epoch: [2; 16],
            first: Place {
                pos: after(n, 0).0,
                now_ms: ms,
            },
        }
    }

    /// What is read, in order: an entry, or a segment's header.
    enum Read {
        E(u8),
        S(u8, i64),
    }
    use Read::{E, S};

    fn check((pos, ms): (LogPos, i64), read: &[Read]) -> bool {
        let mut c = PlaceCheck::new(&archive(), pos, ms);
        for r in read {
            match *r {
                E(n) => c.entry(&entry(n)),
                S(n, at) => c.segment(&segment(n, at)),
            }
        }
        c.verdict().is_ok()
    }

    #[test]
    fn at_the_archives_start() {
        // No segment: the start is the place, its clock not past.
        assert!(check(after(0, 100), &[]));
        assert!(check(after(0, 105), &[]));
        assert!(!check(after(0, 99), &[]));
        // A segment from it: the first entry follows, clock not behind.
        assert!(check(after(0, 105), &[S(0, 100), E(1), E(2)]));
        assert!(!check(after(0, 115), &[S(0, 100), E(1), E(2)]));
        assert!(!check(after(0, 99), &[S(0, 100), E(1)]));
        // Another place at its LSN, or one before it.
        let (mut pos, _) = after(0, 0);
        pos.chain = sum(9);
        assert!(!check((pos, 100), &[S(0, 100), E(1)]));
        pos = after(0, 0).0;
        pos.lsn -= 4096;
        assert!(!check((pos, 100), &[]));
    }

    #[test]
    fn within_a_segment() {
        let read = [S(0, 100), E(1), E(2), E(3)];
        assert!(check(after(1, 110), &read));
        assert!(check(after(1, 119), &read));
        assert!(check(after(1, 120), &read));
        // The entry ending there is past the backup's clock.
        assert!(!check(after(1, 109), &read));
        // The entry beginning there is behind it.
        assert!(!check(after(1, 121), &read));
        // Another commit or chain there.
        let (mut pos, _) = after(1, 0);
        pos.seq += 1;
        assert!(!check((pos, 115), &read));
        pos = after(1, 0).0;
        pos.chain = sum(9);
        assert!(!check((pos, 115), &read));
        // Inside an entry.
        pos = after(1, 0).0;
        pos.lsn -= 512;
        assert!(!check((pos, 115), &read));
        // The archive ends there.
        assert!(check(after(3, 130), &read));
        assert!(!check(after(3, 129), &read));
        // Not reached.
        assert!(!check(after(3, 130), &read[..3]));
    }

    #[test]
    fn across_a_segment_boundary() {
        // Read from the segment ending there, or only the one after.
        for read in [
            &[E(1), S(1, 110), E(2), E(3)][..],
            &[S(1, 110), E(2), E(3)][..],
        ] {
            assert!(check(after(1, 115), read));
            // The one after begins behind the backup's clock.
            assert!(!check(after(1, 121), read));
        }
        // The segment says the entry ending there is past the backup.
        assert!(!check(after(1, 115), &[S(1, 116), E(2)]));
        assert!(!check(after(1, 115), &[E(1), S(1, 116), E(2)]));
        // A segment beginning at the place's LSN at another place.
        let mut other = after(1, 115);
        other.0.chain = sum(9);
        assert!(!check(other, &[S(1, 110), E(2)]));
        // Ended in one segment, the next beginning elsewhere.
        assert!(!check(after(1, 115), &[E(1), S(2, 120), E(3)]));
    }
}
