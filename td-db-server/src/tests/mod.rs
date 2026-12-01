//! The crate's one raw boundary (UNSAFE.md §30) pinned at the source:
//! `nocow_sys.rs` whole, its one instruction, allowance and three
//! value-pinned calls, the files that may name `unsafe` and the one
//! caller; and the kernel's answer on the test's own filesystem.

mod server;

use crate::file::{check_open, prepare_new, FileError};
use crate::nocow_sys::{self, BTRFS_SUPER_MAGIC, FS_NOCOW_FL};
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};

fn sources(dir: &Path, root: &Path, out: &mut Vec<PathBuf>) {
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            sources(&p, root, out);
        } else if p.extension().is_some_and(|x| x == "rs") {
            out.push(p.strip_prefix(root).unwrap().to_path_buf());
        }
    }
}

#[test]
fn the_nocow_boundary_is_one_instruction_and_three_pinned_calls() {
    let raw = include_str!("../nocow_sys.rs");
    let hash = raw.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |h, b| {
        (h ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    });
    // Pins the entire boundary: any change to it is reviewed here and in
    // UNSAFE.md §30.
    assert_eq!(
        hash, 0xc638_7ce3_e1f2_38a9,
        "nocow_sys.rs changed: {hash:#x}"
    );
    assert_eq!(raw.matches("unsafe").count(), 2);
    assert_eq!(raw.matches("#[allow(unsafe_code)]").count(), 1);
    assert_eq!(raw.matches("asm!").count(), 1);
    assert_eq!(raw.matches("syscall3(").count(), 4);
    for pinned in [
        "const FSTATFS: usize = 138;",
        "const IOCTL: usize = 16;",
        "const FS_IOC_GETFLAGS: usize = 0x8008_6601;",
        "const FS_IOC_SETFLAGS: usize = 0x4008_6602;",
        "const STATFS_WORDS: usize = 15;",
        "pub(crate) const FS_NOCOW_FL: u32 = 0x0080_0000;",
        // The set adds the one bit to what was read, and nothing else.
        "pub(crate) fn add_nocow(file: &File) -> Result<u32, (&'static str, io::Error)> {",
        "let next = current | FS_NOCOW_FL;",
    ] {
        assert!(raw.contains(pinned), "{pinned}");
    }
    assert_eq!(
        raw.matches("FS_IOC_SETFLAGS").count(),
        5,
        "two docs, the const, one call and its label"
    );
    assert_eq!(raw.matches("(&next as *const u32)").count(), 1);
    assert!(!raw.contains("nomem") && !raw.contains("from_raw_fd"));
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![];
    sources(&root, &root, &mut files);
    for f in &files {
        let name = f.to_str().unwrap();
        if name.starts_with("tests/") {
            continue;
        }
        let text = fs::read_to_string(root.join(f)).unwrap();
        let unsafe_count = match name {
            "nocow_sys.rs" => 2,
            // `#![deny(unsafe_code)]`.
            "lib.rs" | "main.rs" => 1,
            _ => 0,
        };
        assert_eq!(text.matches("unsafe").count(), unsafe_count, "{name}");
        let caller = matches!(name, "file.rs" | "lib.rs");
        assert!(
            name == "nocow_sys.rs" || text.contains("nocow_sys") == caller,
            "{name}"
        );
    }
    let file = include_str!("../file.rs");
    assert_eq!(file.matches("nocow_sys::fs_type(").count(), 1);
    assert_eq!(file.matches("nocow_sys::flags(").count(), 1);
    assert_eq!(file.matches("nocow_sys::add_nocow(").count(), 1);
    let lib = include_str!("../lib.rs");
    assert!(lib.contains("#![deny(unsafe_code)]\n") && lib.contains("\nmod nocow_sys;\n"));
}

#[test]
fn a_new_store_file_is_nocow_on_btrfs_and_an_open_requires_it() {
    let dir = td_fs::TempDir::new("td-db-nocow").unwrap();
    let new = |name: &str| {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(dir.path().join(name))
            .unwrap()
    };
    let a = new("a");
    if nocow_sys::fs_type(&a).unwrap() != BTRFS_SUPER_MAGIC {
        // Elsewhere both are nothing: the file system overwrites in place.
        prepare_new(&a).unwrap();
        check_open(&a).unwrap();
        return;
    }
    assert_eq!(nocow_sys::flags(&a).unwrap() & FS_NOCOW_FL, 0);
    prepare_new(&a).unwrap();
    assert_ne!(nocow_sys::flags(&a).unwrap() & FS_NOCOW_FL, 0);
    check_open(&a).unwrap();
    // A btrfs file without the flag is refused at every open.
    let b = new("b");
    assert!(matches!(check_open(&b), Err(FileError::CopyOnWrite)));
    // The flag takes only on an empty file: one with bytes stays
    // copy-on-write, and the creation sequence refuses it.
    let c = new("c");
    std::io::Write::write_all(&mut &c, b"x").unwrap();
    assert!(matches!(
        prepare_new(&c),
        Err(FileError::CopyOnWrite) | Err(FileError::Io(..))
    ));
}
