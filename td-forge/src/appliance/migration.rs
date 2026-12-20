//! The next online step toward the packaged schema. The client fixture
//! includes this file to drive a real store through the same steps.
use std::io;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Current,
    Prepare,
    Activate,
}

/// td-db activates only the next version; an older store must first run
/// a build that packages the versions in between.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Behind {
    pub(crate) store: u64,
    pub(crate) packaged: u64,
}

impl std::fmt::Display for Behind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "update to an intermediate forge first: store v{}, binary v{}",
            self.store, self.packaged
        )
    }
}

impl std::error::Error for Behind {}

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
    if active.checked_add(1).is_some_and(|next| next < packaged) {
        return Err(io::Error::other(Behind {
            store: active,
            packaged,
        }));
    }
    match (active.cmp(&packaged), value("migration")?) {
        (std::cmp::Ordering::Equal, _) => Ok(Step::Current),
        (std::cmp::Ordering::Less, "none" | "prepared") => Ok(Step::Prepare),
        (std::cmp::Ordering::Less, "begun" | "ready") => Ok(Step::Activate),
        // A failed migration or a store newer than this build.
        _ => Err(invalid()),
    }
}
