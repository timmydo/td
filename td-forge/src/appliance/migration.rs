//! The next online step toward the packaged schema. The client fixture
//! includes this file to drive a real store through the same steps.
use std::io;

/// Every schema a store may hold before this build's, oldest first, each
/// one version before the next and the last one before the packaged
/// schema. A new schema version appends the one it replaces.
pub(crate) const EARLIER: &[&[u8]] = &[
    include_bytes!("../../schema/forge-v1.tdb"),
    include_bytes!("../../schema/forge-v2.tdb"),
    include_bytes!("../../schema/forge-v3.tdb"),
    include_bytes!("../../schema/forge-v4.tdb"),
    include_bytes!("../../schema/forge-v5.tdb"),
    include_bytes!("../../schema/forge-v6.tdb"),
    include_bytes!("../../schema/forge-v7.tdb"),
    include_bytes!("../../schema/forge-v8.tdb"),
    include_bytes!("../../schema/forge-v9.tdb"),
    include_bytes!("../../schema/forge-v10.tdb"),
    include_bytes!("../../schema/forge-v11.tdb"),
    include_bytes!("../../schema/forge-v12.tdb"),
    include_bytes!("../../schema/forge-v13.tdb"),
    include_bytes!("../../schema/forge-v14.tdb"),
    include_bytes!("../../schema/forge-v15.tdb"),
    include_bytes!("../../schema/forge-v16.tdb"),
    include_bytes!("../../schema/forge-v17.tdb"),
    include_bytes!("../../schema/forge-v18.tdb"),
    include_bytes!("../../schema/forge-v19.tdb"),
    include_bytes!("../../schema/forge-v20.tdb"),
    include_bytes!("../../schema/forge-v21.tdb"),
    include_bytes!("../../schema/forge-v22.tdb"),
    include_bytes!("../../schema/forge-v23.tdb"),
    include_bytes!("../../schema/forge-v24.tdb"),
    include_bytes!("../../schema/forge-v25.tdb"),
    include_bytes!("../../schema/forge-v26.tdb"),
    include_bytes!("../../schema/forge-v27.tdb"),
    include_bytes!("../../schema/forge-v28.tdb"),
    include_bytes!("../../schema/forge-v29.tdb"),
];

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Current,
    /// Migrate the store to `version`, its next: prepare that version's
    /// schema unless td-db has begun building it, then activate it.
    Next {
        version: u64,
        begun: bool,
    },
}

/// A store this build cannot bring to its schema: older than the oldest
/// schema it carries, or newer than its own.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Unsupported {
    store: u64,
    oldest: u64,
    packaged: u64,
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "this forge migrates stores from v{} to v{}: store v{}",
            self.oldest, self.packaged, self.store
        )
    }
}

impl std::error::Error for Unsupported {}

// The oldest version `EARLIER` carries for a build packaging `packaged`.
fn oldest(packaged: u64) -> Option<u64> {
    packaged.checked_sub(u64::try_from(EARLIER.len()).ok()?)
}

/// The schema text of `version` for a build whose own schema `own` is
/// version `packaged`.
pub(crate) fn schema(version: u64, packaged: u64, own: &[u8]) -> Option<&[u8]> {
    if version == packaged {
        return Some(own);
    }
    let index = version.checked_sub(oldest(packaged)?)?;
    EARLIER.get(usize::try_from(index).ok()?).copied()
}

/// The step `td-db-server stats` output calls for when this build
/// packages schema version `packaged`. td-db activates only the next
/// version, so a store further behind takes one step per version.
pub(crate) fn migration(stats: &str, packaged: u64) -> io::Result<Step> {
    let invalid = || io::Error::from(io::ErrorKind::InvalidData);
    let value = |key: &str| {
        stats
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))
            .ok_or_else(invalid)
    };
    let active: u64 = value("version")?.parse().map_err(|_| invalid())?;
    let state = value("migration")?;
    if active == packaged {
        return Ok(Step::Current);
    }
    let oldest = oldest(packaged).ok_or_else(invalid)?;
    if active < oldest || active > packaged {
        return Err(io::Error::other(Unsupported {
            store: active,
            oldest,
            packaged,
        }));
    }
    let version = active.checked_add(1).ok_or_else(invalid)?;
    match state {
        "none" | "prepared" => Ok(Step::Next {
            version,
            begun: false,
        }),
        "begun" | "ready" => Ok(Step::Next {
            version,
            begun: true,
        }),
        // A failed migration.
        _ => Err(invalid()),
    }
}
