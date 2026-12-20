//! The next online step toward the packaged schema. The client fixture
//! includes this file to drive a real store through the same steps.
use std::io;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Current,
    Prepare,
    Activate,
}

/// The step `td-db-server stats` output calls for when this build
/// packages schema version `packaged`.
pub(crate) fn migration(stats: &str, packaged: u64) -> io::Result<Step> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let value = |key: &str| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
            .ok_or_else(invalid)
    };
    let active: u64 = value("version")?.parse().map_err(|_| invalid())?;
    match (active.cmp(&packaged), value("migration")?) {
        (std::cmp::Ordering::Equal, _) => Ok(Step::Current),
        (std::cmp::Ordering::Less, "none" | "prepared") => Ok(Step::Prepare),
        (std::cmp::Ordering::Less, "begun" | "ready") => Ok(Step::Activate),
        // A failed migration or a store newer than this build.
        _ => Err(invalid()),
    }
}
