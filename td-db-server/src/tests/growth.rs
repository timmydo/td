//! The store file sized by its superblock, and offline growth through
//! the engine (DESIGN.md §3).

use crate::file::{self, FileError, NewStore};
use std::fs::OpenOptions;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use td_alloc::Budget;
use td_db::error::Error;
use td_db::io::Storage;
use td_db::layout::BLOCK64;

const SIZE: u64 = 8 << 20;

fn store(dir: &td_fs::TempDir) -> std::path::PathBuf {
    let path = dir.path().join("store");
    file::create(
        &path,
        &NewStore {
            size: SIZE,
            log_bytes: 1 << 20,
            schema: None,
        },
    )
    .unwrap();
    path
}

fn len(path: &Path) -> u64 {
    std::fs::metadata(path).unwrap().len()
}

fn verified(path: &Path) {
    let v = file::verify(path, &mut |_| true).unwrap();
    assert_eq!(v.findings, 0);
}

/// `grow --store` goes through the engine: the store's count is the
/// size asked for, and it verifies. A size not past the store's, off a
/// block, or less than the least growth past it is refused, the file
/// unchanged.
#[test]
fn grow_store_grows_through_the_engine() {
    let dir = td_fs::TempDir::new("db-grow").unwrap();
    let path = store(&dir);
    // Refused against the selected superblock before recovery, which
    // would write a checkpoint (review L7): not a byte changes.
    let before = std::fs::read(&path).unwrap();
    for (size, why) in [
        (SIZE, "store size"),
        (SIZE + 100, "store size"),
        (SIZE + BLOCK64, "a growth of less than the least increment"),
        // Past the ceiling, a block or a tebibyte.
        (td_db::layout::MAX_STORE + BLOCK64, "store size"),
        (2 * td_db::layout::MAX_STORE, "store size"),
    ] {
        assert!(
            matches!(file::grow(&path, size), Err(FileError::Store(Error::Invalid(w))) if w == why),
            "{size}"
        );
        assert!(std::fs::read(&path).unwrap() == before, "{size}");
    }
    file::grow(&path, 3 * SIZE).unwrap();
    assert_eq!(len(&path), 3 * SIZE);
    assert_eq!(file::open_store(&path).unwrap().blocks, 3 * SIZE / BLOCK64);
    verified(&path);
}

/// A caller's allowance that refuses leaves the file and its count as
/// they were, and a retry grows it.
#[test]
fn offline_growth_retries_after_a_caller_refusal() {
    let dir = td_fs::TempDir::new("db-grow-admission").unwrap();
    let path = store(&dir);
    let next = 3 * SIZE;
    let disk = file::open_store(&path).unwrap();
    let denied = Budget::with_reservation_limit(usize::MAX, 0).unwrap();
    assert!(matches!(
        file::grow_storage(&denied, &disk.storage, disk.blocks, next),
        Err(FileError::Store(Error::Alloc))
    ));
    assert_eq!(disk.storage.size().unwrap(), SIZE);
    let admission = Budget::new(usize::MAX).unwrap();
    file::grow_storage(&admission, &disk.storage, disk.blocks, next).unwrap();
    let (store, _, _) = td_db::store::Store::open(&admission, &disk.storage).unwrap();
    assert_eq!(store.superblock().block_count * BLOCK64, next);
}

/// A store whose file holds a tail of garbage past its count, left by
/// a growth that did not finish: every read-write open makes its
/// storage at the count and reports the tail, the file untouched; the
/// store verifies; and the next growth writes the tail over, every
/// block of it the store has not written reading zero.
#[test]
fn a_tail_is_not_the_stores_and_the_next_growth_writes_it_over() {
    let dir = td_fs::TempDir::new("db-grow-tail").unwrap();
    let path = store(&dir);
    let garbage = vec![0x5au8; (3 * BLOCK64) as usize];
    {
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.write_all_at(&garbage, SIZE).unwrap();
    }
    let opened = file::open_store(&path).unwrap();
    assert_eq!(
        (opened.storage.size().unwrap(), opened.blocks, opened.tail),
        (SIZE, SIZE / BLOCK64, 3 * BLOCK64)
    );
    drop(opened);
    verified(&path);
    // An offline command that writes: the file's length and its tail
    // as they were.
    let archive = dir.path().join("archive");
    td_fs::private_dir(&archive).unwrap();
    crate::archive::enable(&path, &archive).unwrap();
    assert_eq!(len(&path), SIZE + 3 * BLOCK64);
    {
        let f = std::fs::File::open(&path).unwrap();
        let mut tail = vec![0u8; garbage.len()];
        f.read_exact_at(&mut tail, SIZE).unwrap();
        assert!(tail == garbage);
    }
    crate::archive::disable(&path).unwrap();
    file::grow(&path, 2 * SIZE).unwrap();
    let admission = Budget::new(usize::MAX).unwrap();
    let disk = file::open_store(&path).unwrap();
    assert_eq!(disk.tail, 0);
    let (_, free, _) = td_db::store::Store::open(&admission, &disk.storage).unwrap();
    let mut block = vec![0u8; BLOCK64 as usize];
    for b in SIZE / BLOCK64..SIZE / BLOCK64 + 3 {
        if !free.is_busy(b) {
            disk.storage.read_at(&mut block, b * BLOCK64).unwrap();
            assert!(block.iter().all(|&x| x == 0), "block {b}");
        }
    }
    drop(disk);
    verified(&path);
}

/// A tail of holes, a file extended sparsely, is written over by the
/// next growth: the grown range is allocated, not a hole.
#[test]
fn a_growth_over_a_tail_of_holes_allocates_it() {
    let dir = td_fs::TempDir::new("db-grow-holes").unwrap();
    let path = store(&dir);
    {
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(2 * SIZE).unwrap();
    }
    assert_eq!(file::open_store(&path).unwrap().tail, SIZE);
    file::grow(&path, 2 * SIZE).unwrap();
    let m = std::fs::metadata(&path).unwrap();
    assert_eq!(m.len(), 2 * SIZE);
    // `st_blocks` counts 512-byte units allocated.
    assert!(m.blocks() * 512 >= 2 * SIZE, "{} units", m.blocks());
    verified(&path);
}

/// A file shorter than its superblock's count is `Corrupt`, not opened
/// at its length.
#[test]
fn a_file_shorter_than_its_count_is_corrupt() {
    let dir = td_fs::TempDir::new("db-grow-short").unwrap();
    let path = store(&dir);
    {
        let f = OpenOptions::new().write(true).open(&path).unwrap();
        f.set_len(SIZE - BLOCK64).unwrap();
    }
    assert!(matches!(
        file::open_store(&path).map(drop),
        Err(FileError::Store(Error::Corrupt(c))) if c.what == "store truncated"
    ));
    assert!(matches!(
        file::grow(&path, 2 * SIZE),
        Err(FileError::Store(Error::Corrupt(_)))
    ));
    assert_eq!(len(&path), SIZE - BLOCK64);
}

/// Every open of a store file that recovers it states the count its
/// storage was made for, the bench's too, and only the file layer makes
/// storage of an existing store's size (DESIGN.md §3). Counted per
/// open: a file's opens are no more than the counts its configurations
/// state (review L5).
#[test]
fn every_file_backed_open_states_its_count() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut opens = 0;
    let mut stack = vec![src];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).unwrap() {
            let p = entry.unwrap().path();
            let name = p.file_name().unwrap().to_string_lossy().into_owned();
            if p.is_dir() {
                if name != "tests" {
                    stack.push(p);
                }
                continue;
            }
            if !name.ends_with(".rs") {
                continue;
            }
            let text = std::fs::read_to_string(&p).unwrap();
            let code = text.as_str();
            let here = code.matches("Engine::open").count();
            let stated = code.matches("expect_blocks: Some(").count();
            assert!(
                here <= stated,
                "{p:?}: {here} opens, {stated} counts stated"
            );
            opens += here;
            if name != "file.rs" {
                for (i, _) in code.match_indices("FileStorage::with_size(") {
                    let rest = &code[i..];
                    let call = &rest[..rest.find(')').unwrap()];
                    assert!(call.ends_with(", 0"), "{p:?}: {call}");
                }
                assert!(!code.contains("file::open("), "{p:?}");
            }
        }
    }
    // The file layer's helper, the server's, recovery's and the bench's.
    assert_eq!(opens, 4);
}

/// Both copies of the store's newest superblock pair at `path` made
/// unreadable, a byte of each flipped; what they held, to put back.
pub(super) fn newest_pair_damaged(path: &Path) -> Vec<(u64, Vec<u8>)> {
    damaged(path, newest_pair(path))
}

/// The slots of the newest superblock pair of the store at `path`.
pub(super) fn newest_pair(path: &Path) -> [u32; 2] {
    let (_, sb) = file::open_read_only(path).unwrap();
    td_db::superblock::pair_slots(sb.sequence)
}

/// [`newest_pair_damaged`] for `slots`, taking no lock: what runs while
/// an open holds it.
fn damaged(path: &Path, slots: [u32; 2]) -> Vec<(u64, Vec<u8>)> {
    let f = OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut saved = Vec::new();
    for slot in slots {
        let at = u64::from(slot) * BLOCK64;
        let mut copy = vec![0u8; td_db::superblock::LEN];
        f.read_exact_at(&mut copy, at).unwrap();
        let mut bad = copy.clone();
        bad[40] ^= 0x10;
        f.write_all_at(&bad, at).unwrap();
        saved.push((at, copy));
    }
    f.sync_all().unwrap();
    saved
}

/// Put back what [`newest_pair_damaged`] saved.
pub(super) fn put_back(path: &Path, saved: &[(u64, Vec<u8>)]) {
    let f = OpenOptions::new().write(true).open(path).unwrap();
    for (at, copy) in saved {
        f.write_all_at(copy, *at).unwrap();
    }
    f.sync_all().unwrap();
}

/// Run `f` between the file layer's next selection of `path` and the
/// engine's (review L4).
pub(super) fn between_selections(path: &Path, f: impl FnOnce() + Send + 'static) {
    let mut h = file::OPENED_HOOK.lock().unwrap_or_else(|p| p.into_inner());
    *h = Some((path.to_path_buf(), Box::new(f)));
}

/// Whether the hook set for `path` ran.
pub(super) fn hook_ran(path: &Path) -> bool {
    let h = file::OPENED_HOOK.lock().unwrap_or_else(|p| p.into_inner());
    !h.as_ref().is_some_and(|(p, _)| p == path)
}

/// A store grown from 8 MiB to 24 MiB: its newest pair counts 24 MiB,
/// the older 8 MiB.
fn grown_store(dir: &td_fs::TempDir) -> std::path::PathBuf {
    let path = store(dir);
    file::grow(&path, 3 * SIZE).unwrap();
    path
}

fn count_through_with_store(path: &Path) -> Result<u64, FileError> {
    let budget = Budget::new(usize::MAX).unwrap();
    file::with_store(&budget, path, &td_db::db::DbConfig::default(), |engine| {
        Ok(engine.superblock().block_count)
    })
}

/// Review L4: the engine selects an older superblock than the file
/// layer did, the newest pair unreadable between the two: the engine
/// refuses the storage made for the newer count, and `with_store`
/// selects and opens again, at the older.
#[test]
fn an_engine_that_selects_an_older_superblock_is_opened_again() {
    // One process-wide hook slot: serialized with every test that sets it.
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new("db-reselect-older").unwrap();
    let path = grown_store(&dir);
    let slots = newest_pair(&path);
    let p = path.clone();
    between_selections(&path, move || {
        damaged(&p, slots);
    });
    assert_eq!(count_through_with_store(&path).unwrap(), SIZE / BLOCK64);
    assert!(hook_ran(&path));
}

/// Review L4: the file layer's read of the newest pair failed and the
/// engine's did not: the engine selects the newer count, refuses the
/// storage made for the older, and `with_store` opens again at the
/// newer.
#[test]
fn a_file_layer_that_selected_an_older_superblock_is_opened_again() {
    // One process-wide hook slot: serialized with every test that sets it.
    let _serial = super::hooks();
    let dir = td_fs::TempDir::new("db-reselect-newer").unwrap();
    let path = grown_store(&dir);
    let saved = newest_pair_damaged(&path);
    let p = path.clone();
    between_selections(&path, move || put_back(&p, &saved));
    assert_eq!(count_through_with_store(&path).unwrap(), 3 * SIZE / BLOCK64);
    assert!(hook_ran(&path));
}
