#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]

//! What the compiler cannot say about td-pdf-view: a manifest of
//! td-alloc, td-pdf, td-pdf-paint, td-primitives and td-ui alone and td-busd's intake
//! sources mounted, `unsafe` forbidden,
//! and a program that opens only the document it is named or the copy
//! the portal hands it in its handoff directory, and runs nothing.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

fn root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).to_path_buf()
}

fn read(path: &str) -> String {
    std::fs::read_to_string(root().join(path)).unwrap()
}

/// A source without its test module: what the program does, not what its
/// tests set up. A source with tests holds them in one module, `tests`,
/// its last item, so nothing of the program can hide behind it.
fn production(source: &str) -> String {
    match source.split_once("\n#[cfg(test)]\nmod tests {\n") {
        Some((production, tests)) => {
            assert!(!tests.contains("\n#[cfg(test)]"), "a second test item");
            assert!(tests.ends_with("\n}\n"), "the test module is not last");
            assert_eq!(tests.matches("\n}\n").count(), 1, "an item after the tests");
            production.to_string()
        }
        None => {
            assert!(
                !source.contains("#[cfg(test)]\nmod "),
                "an unnamed test module"
            );
            source.to_string()
        }
    }
}

/// The td-busd sources the program mounts for its document intake: the
/// bus client, the codec and the portal intake. They reach the session
/// bus's socket and read `/proc/self` for the program's own uid, and
/// nothing else of the filesystem.
const MOUNTED: &[&str] = &[
    "../td-busd/src/bus_client.rs",
    "../td-busd/src/message.rs",
    "../td-busd/src/name.rs",
    "../td-busd/src/portal_intake.rs",
    "../td-busd/src/wire.rs",
];

/// The program: its arguments, the document intake, the render thread
/// and the window.
const PROGRAM: &[&str] = &[
    "intake.rs",
    "main.rs",
    "render.rs",
    "security.rs",
    "text.rs",
    "window.rs",
];

#[test]
fn the_manifest_names_its_five_siblings_and_forbids_unsafe() {
    let manifest = read("Cargo.toml");
    let (_, dependencies) = manifest.split_once("[dependencies]\n").unwrap();
    let lines: Vec<&str> = dependencies
        .lines()
        .take_while(|l| !l.starts_with('['))
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .collect();
    assert_eq!(
        lines,
        [
            "td-alloc = { path = \"../td-alloc\" }",
            "td-pdf = { path = \"../td-pdf\" }",
            "td-pdf-paint = { path = \"../td-pdf-paint\" }",
            "td-primitives = { path = \"../td-primitives\" }",
            "td-ui = { path = \"../td-ui\" }",
        ]
    );
    assert!(manifest.contains("[lints.rust]\nunsafe_code = \"forbid\""));
    // The native case's harness alone, under test.
    let (_, dev) = manifest.split_once("[dev-dependencies]\n").unwrap();
    assert_eq!(
        dev.trim_end(),
        "td-test-compositor = { path = \"../td-test-compositor\" }"
    );
    assert!(!root().join("build.rs").exists(), "no build script");
}

#[test]
fn the_program_opens_the_document_it_is_named_or_handed_and_runs_nothing() {
    let names: BTreeSet<String> = std::fs::read_dir(root().join("src"))
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    let expected: BTreeSet<String> = PROGRAM.iter().map(|s| s.to_string()).collect();
    assert_eq!(names, expected);
    let mut opens = 0;
    for source in PROGRAM {
        let text =
            production(&read(&format!("src/{source}"))).replace("#![forbid(unsafe_code)]", "");
        for word in [
            "std::net",
            "std::process::Command",
            "Command::new",
            "unsafe",
            "td_ui::open",
            "File::create",
            "std::fs::write",
            "read_dir",
        ] {
            assert!(!text.contains(word), "{source} names {word}");
        }
        assert_eq!(
            text.matches("/proc/meminfo").count(),
            usize::from(*source == "main.rs")
        );
        opens += text.matches("File::open").count();
        // Fonts, the theme and the compositor are td-ui's to find.
        assert!(!text.contains("std::fs::read"), "{source} reads a file");
        // The handed copy alone is opened with options, through its held
        // subdirectory, and only in main.rs.
        let options = text.matches("OpenOptions::new()").count();
        let expected = if *source == "main.rs" { 2 } else { 0 };
        assert_eq!(options, expected, "{source} opens a file with options");
    }
    assert_eq!(opens, 2, "the document's path and the memory there is");
    // Only main.rs, the program's arguments and the handed copy, touches
    // the filesystem.
    for source in [
        "intake.rs",
        "render.rs",
        "security.rs",
        "text.rs",
        "window.rs",
    ] {
        let text = production(&read(&format!("src/{source}")));
        assert!(!text.contains("std::fs"), "{source} names std::fs");
    }
    assert!(read("src/main.rs").contains("#![forbid(unsafe_code)]"));
}

/// The handed copy is opened only in the handoff directory `handed` names,
/// after its names are held to the portal's: the subdirectory as a
/// directory without following a link, the copy through that descriptor,
/// read-only, without following a link or waiting on a FIFO, and only a
/// regular file read.
#[test]
fn the_handed_copy_is_opened_read_only_without_following_a_link() {
    let main = read("src/main.rs");
    assert!(main.contains("    handed_in(OPENED, document, budget)\n"));
    assert!(main.contains("const OPENED: &str = \"/home/td/Opened\";"));
    let (_, handed) = main.split_once("fn handed_in(").unwrap();
    let (handed, _) = handed.split_once("\n}\n").unwrap();
    let at = |what: &str| handed.find(what).unwrap_or_else(|| panic!("{what}"));
    let directory = at(".custom_flags(O_DIRECTORY | O_NOFOLLOW)");
    let copy = at(".custom_flags(O_NOFOLLOW | O_NONBLOCK | O_NOCTTY)");
    assert!(at("intake::directory_name") < directory);
    assert!(at("intake::file_name") < directory);
    assert!(directory < at("/proc/self/fd/{}/{}"));
    assert!(at("/proc/self/fd/{}/{}") < copy);
    assert!(copy < at(".is_file()"));
    assert!(at(".is_file()") < at("read(&mut file"));
    assert_eq!(handed.matches(".read(true)").count(), 2);
    assert!(!handed.contains(".write("));
    assert!(!handed.contains(".create("));
    for constant in [
        "const O_NOFOLLOW: i32 = 0x20000;",
        "const O_DIRECTORY: i32 = 0x10000;",
        "const O_NONBLOCK: i32 = 0o4000;",
        "const O_NOCTTY: i32 = 0o400;",
    ] {
        assert!(main.contains(constant), "{constant}");
    }
}

/// main.rs mounts the td-busd sources above and, under test, td-fs's
/// fixture guard, and nothing else; the mounted sources run nothing and
/// open no file.
#[test]
fn the_mounted_sources_are_the_intakes_and_open_nothing() {
    let main = read("src/main.rs");
    let mut mounts: Vec<&str> = main
        .lines()
        .filter_map(|line| line.strip_prefix("#[path = \"../"))
        .filter_map(|line| line.strip_suffix("\"]"))
        .collect();
    mounts.sort_unstable();
    let mut expected: Vec<&str> = MOUNTED.to_vec();
    expected.push("../td-fs/src/temp_dir.rs");
    expected.sort_unstable();
    assert_eq!(mounts, expected);
    // Only main.rs mounts or includes another file.
    for source in PROGRAM.iter().filter(|source| **source != "main.rs") {
        let text = read(&format!("src/{source}"));
        assert!(!text.contains("#[path"), "{source} mounts a file");
        assert!(!text.contains("include!"), "{source} includes a file");
    }
    assert!(main.contains("#[cfg(test)]\n#[path = \"../../td-fs/src/temp_dir.rs\"]"));
    for source in MOUNTED {
        let text = production(&read(source));
        for word in [
            "std::net",
            "Command",
            "unsafe",
            "File::open",
            "File::create",
            "OpenOptions",
            "std::fs::write",
            "std::fs::read",
            "read_dir",
        ] {
            assert!(!text.contains(word), "{source} names {word}");
        }
        // Any path to the filesystem, `std::fs::` or a `fs::` an import
        // shortened, is /proc/self's metadata and nothing else.
        assert!(!text.contains("use std::fs"), "{source} imports std::fs");
        // `std::os::unix::fs::` is the metadata traits, not a way in.
        let filesystem = text.matches("fs::").count() - text.matches("unix::fs::").count();
        let own = text.matches("std::fs::metadata(\"/proc/self\")").count();
        assert_eq!(filesystem, own, "{source} names the filesystem");
    }
}
