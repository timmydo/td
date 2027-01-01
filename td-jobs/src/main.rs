//! Personal session jobs. See DESIGN.md for the schedule and service contract.
mod config;
mod name;
mod run;
mod schedule;
mod session;
mod store;

use name::Name;
use schedule::{Outcome, Record};
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::ExitCode;
use store::Store;
use td_civil_std::now_unix;

type Buffer = [u8; config::BUFFER];
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug)]
enum Error {
    Reported,
    NoLog,
    Reason(&'static str),
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Reported => out.write_str("request refused"),
            Self::NoLog => out.write_str("no log for that job"),
            Self::Reason(reason) => out.write_str(reason),
            Self::Io(error) => error.fmt(out),
        }
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

fn path<'a>(storage: &'a mut [u8], args: fmt::Arguments<'_>) -> Result<&'a Path> {
    td_alloc::format_into(storage, args)
        .map(Path::new)
        .map_err(|_| Error::Reason("path exceeds the Linux pathname limit"))
}

fn read_into<'a>(
    input: impl Read,
    buffer: &'a mut [u8],
    overflow: &'static str,
) -> Result<&'a [u8]> {
    let size = buffer.len();
    let count = io::copy(&mut input.take(size as u64), &mut &mut *buffer)?;
    if count >= size as u64 {
        return Err(Error::Reason(overflow));
    }
    buffer.get(..count as usize).ok_or(Error::Reason(overflow))
}

// Without a readable record there is nowhere safe to remember a notice.
// Keep just those names in the dispatcher until repair or removal.
struct Stalled {
    name: Name,
    seen: bool,
    notified: bool,
}

struct ScanWarnings {
    directory: bool,
    names: bool,
    stalled: Vec<Stalled>,
    admission: td_alloc::Alloc,
}

impl ScanWarnings {
    fn new(admission: td_alloc::Alloc) -> Self {
        Self {
            directory: false,
            names: false,
            stalled: Vec::new(),
            admission,
        }
    }

    fn stalled(&mut self, control: &Path, name: Name, error: Error) -> Result<()> {
        let mut first = false;
        let warning = match self.stalled.iter_mut().find(|w| w.name == name) {
            Some(warning) => warning,
            None => {
                first = true;
                td_alloc::push_in(
                    &self.admission,
                    &mut self.stalled,
                    Stalled {
                        name,
                        seen: true,
                        notified: false,
                    },
                )
                .map_err(|_| Error::Reason("cannot reserve space for a stalled job notice"))?;
                self.stalled
                    .last_mut()
                    .ok_or(Error::Reason("missing stalled job notice"))?
            }
        };
        warning.seen = true;
        if !warning.notified {
            warning.notified = matches!(session::notice(control, name, true), Ok(true));
        }
        if first {
            Err(error)
        } else {
            Ok(())
        }
    }

    fn take_notice(&mut self, name: Name) -> bool {
        let mut notified = false;
        self.stalled.retain(|w| {
            if w.name == name {
                notified = w.notified;
                return false;
            }
            true
        });
        notified
    }
}

struct Session<'a> {
    home: &'a str,
    uid: u32,
    control: &'a Path,
}

impl Session<'_> {
    fn state<'a>(&self, storage: &'a mut [u8], create: bool) -> Result<&'a Path> {
        let dir = path(storage, format_args!("{}/.local/state/td-jobs", self.home))?;
        if create {
            td_fs::private_dir(dir)?;
        } else {
            td_fs::check_private_dir(dir)?;
        }
        Ok(dir)
    }

    fn store(&self, name: Name, create: bool) -> Result<Option<Store>> {
        match self.state(&mut [0; 4096], create) {
            Err(Error::Io(e)) if !create && e.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => {
                result?;
            }
        }
        Store::open(
            path(
                &mut [0; 4096],
                format_args!("{}/.local/state/td-jobs/{name}", self.home),
            )?,
            create,
        )
    }

    fn config<'a>(&self, storage: &'a mut [u8]) -> Result<&'a Path> {
        let directory = path(storage, format_args!("{}/.config/td-jobs", self.home))?;
        let metadata = fs::symlink_metadata(directory)?;
        if !metadata.is_dir() {
            return Err(Error::Reason(
                "~/.config/td-jobs must be a directory, not a link",
            ));
        }
        config::trusted(&metadata, self.uid)?;
        Ok(directory)
    }

    fn read<'a>(&self, name: Name, buffer: &'a mut Buffer) -> Result<config::Job<'a>> {
        let mut storage = [0; 4096];
        let file = path(
            &mut storage,
            format_args!("{}/.config/td-jobs/{name}", self.home),
        );
        config::read(file?, self.uid, buffer)
    }

    fn each(
        &self,
        mut visit: impl FnMut(&std::ffi::OsStr, Result<Name>) -> Result<()>,
    ) -> Result<()> {
        let mut storage = [0; 4096];
        let directory = match self.config(&mut storage) {
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            other => other?,
        };
        for entry in fs::read_dir(directory)? {
            let file = entry?.file_name();
            if file.as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let name = file
                .to_str()
                .ok_or(Error::Reason("job name is not UTF-8"))
                .and_then(|s| Name::parse(s).map_err(Error::Reason));
            visit(&file, name)?;
        }
        Ok(())
    }

    fn scan(&self, buffer: &mut Buffer, reported: &mut ScanWarnings, log: &mut impl Write) {
        for warning in &mut reported.stalled {
            warning.seen = false;
        }
        let mut bad_name = false;
        let entries = self.each(|file, name| {
            match name {
                Ok(name) => {
                    if let Err(e) = self.check(name, false, buffer, reported) {
                        let _ = writeln!(log, "td-jobs: {file:?}: {e}");
                    }
                }
                Err(e) => {
                    // Invalid names cannot have records. List them all on
                    // demand without keeping a set of names in the daemon.
                    if !reported.names {
                        let _ = writeln!(
                            log,
                            "td-jobs: {file:?}: {e}. Run td-jobs for the full list."
                        );
                        reported.names = true;
                    }
                    bad_name = true;
                }
            }
            Ok(())
        });
        if let Err(e) = entries {
            if !reported.directory {
                let _ = writeln!(log, "td-jobs: scan: {e}");
            }
            reported.directory = true;
        } else {
            reported.directory = false;
            reported.names = bad_name;
            reported.stalled.retain(|w| w.seen);
        }
    }

    fn locked_record(&self, name: Name) -> Result<Option<(Store, Record)>> {
        let store = self
            .store(name, true)?
            .ok_or(Error::Reason("no job directory"))?;
        if !store.lock()? {
            return Ok(None);
        }
        let record = store.load()?;
        Ok(Some((store, record)))
    }

    fn check(
        &self,
        name: Name,
        manual: bool,
        buffer: &mut Buffer,
        reported: &mut ScanWarnings,
    ) -> Result<()> {
        if manual {
            self.config(&mut [0; 4096])?;
        }
        let job = self.read(name, buffer);
        if let Err(Error::Io(e)) = &job {
            if e.kind() == io::ErrorKind::NotFound {
                return if manual {
                    Err(Error::Reason("no such job"))
                } else {
                    Ok(())
                };
            }
        }
        let (store, previous) = match self.locked_record(name) {
            Ok(Some(pair)) => pair,
            Ok(None) if manual => return Err(Error::Reason("already running")),
            Ok(None) => return Ok(()),
            Err(e) if manual => return Err(e),
            Err(e) => return reported.stalled(self.control, name, e),
        };
        let mut record = previous;
        record.notified |= reported.take_notice(name);
        let now = now_unix();
        record.correct_clock(now);
        if job.is_err() {
            record.invalid = true;
        }
        if let Err(e) = session::notify(self.control, name, &mut record) {
            eprintln!("td-jobs: {name}: notice pending: {e}");
        }
        if record != previous {
            store.save(record)?;
        }
        let job = match job {
            Err(_) if !manual && previous.invalid => return Ok(()),
            other => other?,
        };
        if !manual && record.due(job.every) > now {
            return Ok(());
        }
        if !session::unlocked(self.control)? {
            return if manual {
                Err(Error::Reason("desktop locked"))
            } else {
                Ok(())
            };
        }
        // The lock-state request can take time. Honor an edit or removal
        // made while the compositor was answering.
        self.config(&mut [0; 4096])?;
        let job = self.read(name, buffer)?;
        if !manual && record.due(job.every) > now_unix() {
            return Ok(());
        }
        run::start(self, name, &store, job, record, manual)
    }

    fn list(&self, out: &mut impl Write) -> Result<()> {
        let mut buffer = [0; config::BUFFER];
        let now = now_unix();
        let mut empty = true;
        self.each(|file, name| {
            empty = false;
            let name = match name {
                Ok(name) => name,
                Err(e) => {
                    writeln!(out, "{file:?}  failed ({e})")?;
                    return Ok(());
                }
            };
            write!(out, "{name}  ")?;
            let status = self.status(name);
            let (mut record, running) = match status {
                Ok(status) => status,
                Err(e) => {
                    writeln!(out, "failed (reading state: {e})")?;
                    return Ok(());
                }
            };
            record.correct_clock(now);
            match record.outcome {
                Outcome::Never => write!(out, "never run")?,
                Outcome::Running if running => {
                    write!(out, "running since {}", Stamp(record.started))?
                }
                Outcome::Running => write!(out, "last {} interrupted", Stamp(record.started))?,
                outcome => write!(out, "last {} {outcome}", Stamp(record.started))?,
            }
            match self.read(name, &mut buffer) {
                Err(e) => writeln!(out, "  failed (configuration: {e})")?,
                Ok(job) => {
                    write!(out, "  every {}  ", job.every.word())?;
                    if running {
                        let due = record.regular_due(job.every);
                        if due <= now {
                            writeln!(out, "due after completion")?;
                        } else {
                            writeln!(out, "due {} or on completion if later", Stamp(due))?;
                        }
                    } else {
                        let due = record.due(job.every);
                        let kind = if record.failed()
                            && !record.invalid
                            && due < record.regular_due(job.every)
                        {
                            "retry"
                        } else {
                            "due"
                        };
                        if due <= now {
                            writeln!(out, "{kind} now")?;
                        } else {
                            writeln!(out, "{kind} {}", Stamp(due))?;
                        }
                    }
                }
            }
            Ok(())
        })?;
        if empty {
            writeln!(out, "No jobs in ~/.config/td-jobs")?;
        }
        Ok(())
    }

    fn status(&self, name: Name) -> Result<(Record, bool)> {
        let Some(store) = self.store(name, false)? else {
            return Ok((Record::default(), false));
        };
        let record = store.load()?;
        Ok((record, record.outcome == Outcome::Running && store.busy()?))
    }
}

struct Stamp(i64);

impl fmt::Display for Stamp {
    fn fmt(&self, out: &mut fmt::Formatter<'_>) -> fmt::Result {
        match td_civil::unix_to_civil_utc_checked(self.0) {
            Some(date) => write!(out, "{date} UTC"),
            None => write!(out, "@{}", self.0),
        }
    }
}

const USAGE: &str = "usage: td-jobs [run NAME | log NAME]";

fn execute(mut args: impl Iterator<Item = std::ffi::OsString>, out: &mut impl Write) -> Result<()> {
    let verb = args.next();
    if verb.as_deref() == Some(std::ffi::OsStr::new("--help")) {
        writeln!(out, "{USAGE}")?;
        writeln!(
            out,
            "Put one file per job in ~/.config/td-jobs with two lines, for example"
        )?;
        writeln!(
            out,
            "every = day\nrun = sh bin/backup.sh\nChoose hour, day or week."
        )?;
        return Ok(());
    }
    let uid = fs::metadata("/proc/self")?.uid();
    if uid == 0 {
        return Err(Error::Reason("personal jobs cannot run as root"));
    }
    let home = std::env::var("HOME").map_err(|_| Error::Reason("missing HOME"))?;
    if !Path::new(&home).is_absolute() {
        return Err(Error::Reason("HOME must be an absolute directory"));
    }
    let mut session = Session {
        home: &home,
        uid,
        control: Path::new(""),
    };
    let Some(verb) = verb else {
        return session.list(out);
    };
    let value = args.next().ok_or(Error::Reason(USAGE))?;
    if verb == "--worker" {
        let name =
            Name::parse(value.to_str().ok_or(Error::Reason(USAGE))?).map_err(Error::Reason)?;
        let run = args.next().ok_or(Error::Reason(USAGE))?;
        if args.next().is_some() {
            return Err(Error::Reason(USAGE));
        }
        let store = session
            .store(name, false)?
            .ok_or(Error::Reason("missing job state"))?;
        return run::work(
            store.worker()?,
            run.to_str().ok_or(Error::Reason(USAGE))?,
            out,
        );
    }
    if args.next().is_some() {
        return Err(Error::Reason(USAGE));
    }
    if verb == "serve" {
        session.control = Path::new(&value);
        let root = File::open(session.state(&mut [0; 4096], true)?)?;
        return session::serve(&session, root);
    }
    let name = Name::parse(value.to_str().ok_or(Error::Reason(USAGE))?).map_err(Error::Reason)?;
    if verb == "run" {
        let root = match session.state(&mut [0; 4096], false) {
            Err(Error::Io(e)) if e.kind() == io::ErrorKind::NotFound => {
                return Err(Error::Reason("td-jobs session service is not running"));
            }
            path => File::open(path?)?,
        };
        return session::request(&root, name, out);
    }
    if verb == "log" {
        return session
            .store(name, false)?
            .ok_or(Error::NoLog)?
            .print_log(out);
    }
    Err(Error::Reason(USAGE))
}

fn main() -> ExitCode {
    let mut out = io::stdout().lock();
    match execute(std::env::args_os().skip(1), &mut out)
        .and_then(|()| out.flush().map_err(Error::Io))
    {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::Reported) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("td-jobs: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stalled_names_are_forgotten_on_removal_and_refusal_never_launches() -> Result<()> {
        let home = td_fs::TempDir::new("jobs-stalled")?;
        let directory = home.join(".config/td-jobs");
        td_fs::private_dir(&directory)?;
        let config = directory.join("daily");
        fs::write(&config, "every = day\nrun = missing\n")?;
        let folder = home.join(".local/state/td-jobs/daily");
        td_fs::private_dir(&folder)?;
        fs::write(folder.join("record"), "corrupt")?;
        let jobs = Session {
            home: home.to_str().unwrap(),
            uid: fs::metadata(&directory)?.uid(),
            control: Path::new("unused"),
        };
        let mut buffer = [0; config::BUFFER];
        let mut log = Vec::new();
        let mut refused = ScanWarnings::new(td_alloc::Alloc::new(0));
        jobs.scan(&mut buffer, &mut refused, &mut log);
        assert!(String::from_utf8_lossy(&log).contains("cannot reserve space"));
        assert!(refused.stalled.is_empty());
        let mut reported = ScanWarnings::new(td_alloc::Alloc::new(1));
        log.clear();
        jobs.scan(&mut buffer, &mut reported, &mut log);
        assert!(String::from_utf8_lossy(&log).contains("invalid job record"));
        log.clear();
        jobs.scan(&mut buffer, &mut reported, &mut log);
        assert!(log.is_empty());
        assert_eq!(reported.stalled.len(), 1);
        fs::remove_file(config)?;
        jobs.scan(&mut buffer, &mut reported, &mut log);
        assert!(reported.stalled.is_empty());
        assert_eq!(fs::read(folder.join("record"))?, b"corrupt");
        Ok(())
    }

    #[test]
    fn scan_warns_once_until_repaired_and_the_list_keeps_every_name() -> Result<()> {
        let home = td_fs::TempDir::new("jobs-scan")?;
        let directory = home.join(".config/td-jobs");
        td_fs::private_dir(&directory)?;
        let jobs = Session {
            home: home.to_str().unwrap(),
            uid: fs::metadata(&directory)?.uid(),
            control: Path::new("unused"),
        };
        let mut buffer = [0; config::BUFFER];
        let mut reported = ScanWarnings::new(td_alloc::Alloc::UNLIMITED);
        let mut scan = || {
            let mut log = Vec::new();
            jobs.scan(&mut buffer, &mut reported, &mut log);
            String::from_utf8(log).unwrap()
        };
        for _ in 0..2 {
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o770))?;
            assert!(scan().contains("writable by others"));
            assert!(scan().is_empty());
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700))?;
            fs::write(directory.join("bad name"), [])?;
            fs::write(directory.join("bad!"), [])?;
            assert_eq!(scan().lines().count(), 1);
            assert!(scan().is_empty());
            let mut list = Vec::new();
            jobs.list(&mut list)?;
            let list = String::from_utf8(list).unwrap();
            assert!(list.contains("bad name") && list.contains("bad!"));
            fs::remove_file(directory.join("bad name"))?;
            fs::remove_file(directory.join("bad!"))?;
            assert!(scan().is_empty());
        }
        Ok(())
    }
}
