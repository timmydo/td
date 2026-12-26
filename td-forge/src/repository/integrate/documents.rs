//! The paths of which `ready` checks nothing. A test of td-builder's
//! compares this with what it selects, so this file stands alone.

/// Whether a change of this path selects no check. It names the places whose
/// documents nothing builds or reads: any other gets a whole check, also a
/// place that is new. No slash follows td-profiler's name here, as it would
/// make this crate a reader of that one's files.
pub(super) fn unchecked(path: &[u8]) -> bool {
    if path == b".gitignore" {
        return true;
    }
    let places: [&[u8]; 3] = [b"applications/", b"td-", b"unsafe/"];
    let placed = !path.contains(&b'/') || places.iter().any(|start| path.starts_with(start));
    placed && path.ends_with(b".md") && !path.starts_with(b"td-profiler")
}
