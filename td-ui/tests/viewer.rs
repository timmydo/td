#![allow(clippy::unwrap_used)]

//! The PDF viewer found beside a program's file (`viewer::beside`).

// The shared temporary-tree guard (AGENTS.md "Parallel work"), compiled
// in because td-ui, the leaf, names no dependency.
#[path = "../../td-fs/src/temp_dir.rs"]
mod temp_dir;

use std::os::unix::fs::PermissionsExt;
use td_ui::viewer::{beside, PROGRAM};

#[test]
fn the_viewer_is_found_beside_the_program_as_a_file_it_may_run() {
    let dir = temp_dir::TempDir::new("td-ui-viewer").unwrap();
    let exe = dir.path().join("td-mail");
    std::fs::write(&exe, b"").unwrap();
    assert_eq!(beside(&exe), None);
    let viewer = dir.path().join(PROGRAM);
    std::fs::write(&viewer, b"").unwrap();
    std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(beside(&exe), None, "not one it may run");
    // Writable by another, it is not trusted.
    std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o775)).unwrap();
    assert_eq!(beside(&exe), None, "group-writable");
    std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o757)).unwrap();
    assert_eq!(beside(&exe), None, "other-writable");
    std::fs::set_permissions(&viewer, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(beside(&exe), Some(viewer.clone()));
    // A directory of that name is none.
    std::fs::remove_file(&viewer).unwrap();
    std::fs::create_dir(&viewer).unwrap();
    assert_eq!(beside(&exe), None);
}

#[test]
fn only_a_refusal_hands_the_file_back() {
    // Stand-ins, where the host has them: `ls` of a path that is not
    // there ends with 2, `REFUSED`, as td-pdf-view refusing a document
    // does; `false` with 1, as a viewer ending some other way after its
    // window; `true` with 0.
    let ls = std::path::Path::new("/bin/ls");
    let failing = std::path::Path::new("/bin/false");
    let succeeding = std::path::Path::new("/bin/true");
    if ![ls, failing, succeeding].iter().all(|p| p.is_file()) {
        return;
    }
    assert_eq!(td_ui::viewer::REFUSED, 2);
    let document = std::path::Path::new("/nonexistent/a.pdf");
    for (viewer, refused) in [(ls, true), (failing, false), (succeeding, false)] {
        let (tell, told) = std::sync::mpsc::channel();
        td_ui::viewer::open_file(viewer, document, move || {
            let _ = tell.send(());
        })
        .unwrap();
        let answered = told.recv_timeout(std::time::Duration::from_secs(10));
        assert_eq!(answered.is_ok(), refused, "{}", viewer.display());
    }
}

#[test]
fn a_link_in_the_viewers_place_is_not_one() {
    let dir = temp_dir::TempDir::new("td-ui-viewer-link").unwrap();
    let exe = dir.path().join("td-mail");
    std::fs::write(&exe, b"").unwrap();
    let real = dir.path().join("elsewhere");
    std::fs::write(&real, b"").unwrap();
    std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&real, dir.path().join(PROGRAM)).unwrap();
    assert_eq!(beside(&exe), None);
}
