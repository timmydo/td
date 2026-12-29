//! The step of a store from the version of the schema before this program's
//! to the program's own (SERVER.md, "A new version of the store"). The
//! store's server does the work. Whoever asks for it can be interrupted
//! anywhere and ask again, as each time begins at where the store is.
//!
//! The store holds the text of its own schema, so the program carries none
//! of an earlier version. It needs one only to take a store further than one
//! version.
use std::{
    fs,
    io::{self, Write},
    path::Path,
    process::{Command, Stdio},
    time::Duration,
};
use td_mta_schema::SCHEMA;

/// What the system writes once it has found itself well, after which it does
/// not go back to the one before by itself (td-svc's `bootsuccess`).
pub const HEALTH: &str = "/run/td-boot-success-ok";
const WELL: &str = "td-boot-success-v1";

/// A step that did not move for so long needs a person (LIMITS.md of
/// td-mta-schema).
pub const STILL: Duration = Duration::from_secs(30 * 60);

/// A running store's server and its program.
#[derive(Clone, Copy)]
pub struct Database<'a> {
    pub program: &'a Path,
    pub run: &'a Path,
}

impl Database<'_> {
    /// What one of its commands says, given `input`. It says on standard
    /// error why it fails.
    fn command(&self, name: &str, more: &[&str], input: &str) -> io::Result<String> {
        let mut command = Command::new(self.program);
        command.arg(name).arg("--run").arg(self.run).args(more);
        command.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = command.spawn()?;
        // It reads all of its input before it says anything, and one that
        // failed reads none.
        let sent = match child.stdin.take() {
            Some(mut stdin) => stdin.write_all(input.as_bytes()),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        };
        let output = child.wait_with_output()?;
        if !output.status.success() {
            return Err(io::Error::other("a command of td-db-server failed"));
        }
        sent?;
        String::from_utf8(output.stdout).map_err(|_| io::ErrorKind::InvalidData.into())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    /// The store has this program's version.
    Same,
    /// It has the version before, and nothing was done.
    Before,
    /// The server is about to begin.
    Starting,
    /// It was asked to begin and did not.
    Refused,
    /// Its indexes are being built.
    Building,
    /// They are built.
    Built,
    /// What is stored does not fit the new version.
    Failed,
    /// It has a version that this program does not know, or that is more
    /// than one behind.
    Unknown,
}

impl State {
    pub fn name(self) -> &'static str {
        match self {
            Self::Same => "done",
            Self::Before => "waiting",
            Self::Starting => "starting",
            Self::Refused => "refused",
            Self::Building => "building",
            Self::Built => "built",
            Self::Failed => "failed",
            Self::Unknown => "unknown",
        }
    }
}

/// Where a store is on its way to this program's version.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Place {
    pub store: u64,
    pub program: u64,
    pub state: State,
    /// How many rows were read for the new indexes, of how many.
    pub rows: u64,
    pub most: u64,
    /// For how long nothing has moved.
    pub still: Duration,
    /// How many bytes the server lacked when it refused to begin.
    pub short: u64,
    /// Whether a step is begun, to whichever version.
    begun: bool,
}

impl Place {
    fn read(stats: &str, program: u64) -> io::Result<Self> {
        let word = |name: &str| {
            let mut lines = stats.lines();
            lines.find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
        };
        let number = |name: &str| word(name)?.parse::<u64>().ok();
        let read = || {
            let store = number("version")?;
            let migration = word("migration")?;
            Some(Self {
                store,
                program,
                state: if store == program {
                    State::Same
                } else if store.checked_add(1) != Some(program) {
                    State::Unknown
                } else {
                    match migration {
                        "none" => State::Before,
                        "prepared" => State::Starting,
                        "refused" => State::Refused,
                        "begun" => State::Building,
                        "ready" => State::Built,
                        _ => State::Failed,
                    }
                },
                rows: number("migration_rows")?,
                most: number("migration_rows_most")?,
                still: Duration::from_millis(number("migration_idle_ms")?),
                short: number("migration_short_bytes")?,
                begun: !matches!(migration, "none" | "prepared" | "refused"),
            })
        };
        read().ok_or_else(|| io::ErrorKind::InvalidData.into())
    }

    /// Whether only a person can help now.
    pub fn stuck(&self) -> bool {
        match self.state {
            State::Same => false,
            State::Before | State::Starting | State::Building | State::Built => self.still > STILL,
            State::Refused | State::Failed | State::Unknown => true,
        }
    }
}

/// Where the store is on its way to `version`, the program's.
pub fn look(db: Database<'_>, version: u64) -> io::Result<Place> {
    Place::read(&db.command("stats", &[], "")?, version)
}

/// Take the store as far on its way to `version`, the program's, as it goes
/// at once if it `may` leave the one it has, and say where it is then.
pub fn advance(db: Database<'_>, version: u64, may: bool) -> io::Result<Place> {
    let mut place = look(db, version)?;
    if !may && place.state != State::Same {
        return Ok(place);
    }
    if matches!(
        place.state,
        State::Before | State::Starting | State::Refused
    ) {
        // The server reads the schema from a path: here its input.
        let prepared = db.command("prepare", &["--schema", "/proc/self/fd/0"], SCHEMA)?;
        if !prepared.contains("to begin") {
            db.command("activate", &[], "")?;
        } else if db.command("begin", &[], "").is_err() {
            return look(db, version);
        }
        place = look(db, version)?;
    }
    if place.state == State::Built {
        db.command("activate", &[], "")?;
        place = look(db, version)?;
    } else if place.state == State::Same && place.begun {
        // A newer system began it and is gone. One that failed would keep
        // every change out of the store.
        db.command("cancel", &[], "")?;
    }
    Ok(place)
}

/// Whether the system found itself well, which it notes in the file `at`.
pub fn system_is_well(at: &Path) -> bool {
    fs::read_to_string(at).is_ok_and(|text| text.trim_end() == WELL)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn place(version: u64, migration: &str, still: u64) -> Place {
        let stats = format!(
            "version {version}\nmigration {migration}\nmigration_rows 5\n\
             migration_rows_most 9\nmigration_idle_ms {still}\n\
             migration_short_bytes 0\n"
        );
        Place::read(&stats, 7).unwrap()
    }

    #[test]
    fn a_step_is_left_to_a_person_only_when_nothing_else_helps() {
        let long = 30 * 60 * 1000;
        for (version, migration, state, now, later) in [
            (7, "none", State::Same, false, false),
            (7, "failed", State::Same, false, false),
            (6, "none", State::Before, false, true),
            (6, "prepared", State::Starting, false, true),
            (6, "refused", State::Refused, true, true),
            (6, "begun", State::Building, false, true),
            (6, "ready", State::Built, false, true),
            (6, "failed", State::Failed, true, true),
            (5, "none", State::Unknown, true, true),
            (8, "none", State::Unknown, true, true),
            (u64::MAX, "none", State::Unknown, true, true),
        ] {
            let place = |still| place(version, migration, still);
            assert_eq!(place(0).state, state, "{version} {migration}");
            assert_eq!(place(long).stuck(), now, "{version} {migration}");
            assert_eq!(place(long + 1).stuck(), later, "{version} {migration}");
        }
        assert_eq!(
            (place(6, "begun", 0).rows, place(6, "begun", 0).most),
            (5, 9)
        );
        assert!(Place::read("version 6\nmigration none\n", 7).is_err());
    }
}
