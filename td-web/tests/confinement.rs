//! Source contract for Downloads publication. td-editor's confinement
//! tests also pin the complete td-fs raw layer shared with this client.
#![forbid(unsafe_code)]
#![allow(clippy::unwrap_used)]

use std::path::Path;

fn calls(path: &Path) -> usize {
    if path.is_dir() {
        return std::fs::read_dir(path)
            .unwrap()
            .map(|child| calls(&child.unwrap().path()))
            .sum();
    }
    if path.extension().is_some_and(|ext| ext == "rs") {
        std::fs::read_to_string(path)
            .unwrap()
            .matches("publish_unnamed")
            .count()
    } else {
        0
    }
}

#[test]
fn only_saves_publish_an_unnamed_synced_file() {
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    assert_eq!(calls(&src), 1);
    let file = include_str!("../src/save.rs");
    let mut body = file.split_once("fn store_with(").unwrap().1;
    for required in [
        "store_with_sync(admission, directory, name, write, File::sync_all, publish)",
        "let fd = directory.as_raw_fd();",
        "let mut file = OpenOptions::new()",
        ".mode(MODE)",
        ".custom_flags(O_TMPFILE)",
        "write(&mut file)?;",
        "sync(&file).map_err(Refusal::Write)?;",
        "if !publish() {",
        "td_fs::publish_unnamed(&file, directory, candidate.as_ref())",
        "unsynced: directory.sync_all().err()",
    ] {
        body = body.split_once(required).unwrap().1;
    }
}
