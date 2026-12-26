//! The two records the desktop's status bar reads (td-update/ADMIN.md, "The
//! bar's records"). The compositor takes only whole, exact ones, so the
//! format is its reader's too: td-compositor/src/update_status.rs.

use crate::allocation::format_into;
use crate::protocol::{valid_digest, CURRENT_SLOT, DEFAULT_BOOT_ATTEMPTS};
use crate::{io, present, Result, O_NOFOLLOW};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{chown, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

const DIRECTORY: &str = "/run/td-update-status";
/// The compositor's private group, the records' only reader beside root.
const COMPOSITOR_GID: u32 = 993;
const UPTIME: &str = "/proc/uptime";
const RECORD: usize = 65;
/// How often a running job's record changes, so its reader can tell a live
/// service from one that stopped.
pub(crate) const BEAT: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Step {
    Queued,
    Fetching,
    Downloading,
    Verifying,
    Building,
    Installing,
    RollingBack,
    Restarting,
    RolledBack,
    Failed,
    RollbackFailed,
    RebootFailed,
}

const STEPS: &[(Step, &str)] = &[
    (Step::Queued, "queued"),
    (Step::Fetching, "fetching"),
    (Step::Downloading, "downloading"),
    (Step::Verifying, "verifying"),
    (Step::Building, "building"),
    (Step::Installing, "installing"),
    (Step::RollingBack, "rolling-back"),
    (Step::Restarting, "restarting"),
    (Step::RolledBack, "rolled-back"),
    (Step::Failed, "failed"),
    (Step::RollbackFailed, "rollback-failed"),
    (Step::RebootFailed, "reboot-failed"),
];

/// How a job ended, as far as the bar tells endings apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum End {
    Done,
    Cancelled,
    Failed,
}

/// The newest job as the bar shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Record {
    step: Step,
    /// The machine's uptime, in whole seconds, when the job was queued.
    start: u64,
    reboots: bool,
    beat: u64,
}

impl Record {
    fn line<'a>(&self, storage: &'a mut [u8; RECORD]) -> Result<&'a str> {
        let (_, word) = STEPS
            .iter()
            .find(|(step, _)| *step == self.step)
            .ok_or("bar step has no word")?;
        let reboots = if self.reboots { "reboot" } else { "stay" };
        let (start, beat) = (self.start, self.beat);
        let line = format_into(
            storage,
            format_args!("{word:<15} {start:020} {reboots:<6} {beat:020}\n"),
        )
        .map_err(|_| "bar record does not fit")?;
        Ok(line)
    }

    /// Only the step of a record this service wrote before it restarted.
    fn step_of(line: &str) -> Option<Step> {
        let word = line.split(' ').next()?;
        STEPS
            .iter()
            .find(|(_, name)| *name == word)
            .map(|(step, _)| *step)
    }

    /// The record once the job records `phase`; a phase the bar does not
    /// tell from the one before leaves it alone.
    fn after(self, phase: &str) -> Self {
        let rollback = self.step == Step::RollingBack;
        let step = match phase {
            "fetching main" => Step::Fetching,
            "downloading signed release" => Step::Downloading,
            "verifying signed release" => Step::Verifying,
            "building" => Step::Building,
            "installing" => Step::Installing,
            "reboot requested" if rollback => Step::RolledBack,
            "reboot requested" => Step::Restarting,
            _ => self.step,
        };
        Self { step, ..self }
    }

    /// What stays once the job is over. Only a failure and a restart under
    /// way do: an installed update is the other record's to tell.
    fn ended(self, end: End) -> Option<Self> {
        let restarting = matches!(self.step, Step::Restarting | Step::RolledBack);
        let step = match end {
            End::Done if restarting => self.step,
            End::Failed if restarting => Step::RebootFailed,
            End::Failed if self.step == Step::RollingBack => Step::RollbackFailed,
            End::Failed => Step::Failed,
            End::Done | End::Cancelled => return None,
        };
        Some(Self { step, ..self })
    }
}

/// A record and the name it is written under before it is renamed.
#[derive(Clone, Copy, Debug)]
struct Slot {
    path: &'static str,
    next: &'static str,
}

/// Where the records are and what they are made from. The service has one;
/// so does the installation a local consent runs beside it.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Bar {
    job: Slot,
    ready: Slot,
    lock: &'static str,
    group: u32,
    volume: &'static str,
    /// `volume`'s selector of the next boot and its boot attempt records.
    current: &'static str,
    attempts: &'static str,
    running: &'static str,
}

const INSTALLED: Bar = Bar {
    job: Slot {
        path: "/run/td-update-status/job",
        next: "/run/td-update-status/job.next",
    },
    ready: Slot {
        path: "/run/td-update-status/ready",
        next: "/run/td-update-status/ready.next",
    },
    lock: "/run/td-update-status/lock",
    group: COMPOSITOR_GID,
    volume: "/run/td-volume",
    current: "/run/td-volume/td/boot/current",
    attempts: "/run/td-volume/td/boot/attempts",
    running: "/run/td-deployment",
};

/// Every failure here costs the bar's words alone, never the job.
fn report(outcome: Result<()>) {
    if let Err(error) = outcome {
        eprintln!("td-update: status bar record: {error}");
    }
}

impl Bar {
    /// None where the directory is not root's and the compositor's alone.
    pub(crate) fn installed() -> Option<Self> {
        let checked = super::admin::directory(Path::new(DIRECTORY), 0, COMPOSITOR_GID, 0o750);
        let usable = checked.is_ok();
        report(checked);
        usable.then_some(INSTALLED)
    }

    fn publish(&self, slot: Slot, bytes: &[u8]) -> Result<()> {
        remove(slot.next)?;
        let mut file = io(
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(slot.next),
            "create bar record",
        )?;
        io(file.write_all(bytes), "write bar record")?;
        io(
            chown(slot.next, None, Some(self.group)),
            "give bar record its reader",
        )?;
        io(
            file.set_permissions(fs::Permissions::from_mode(0o640)),
            "protect bar record",
        )?;
        io(fs::rename(slot.next, slot.path), "publish bar record")
    }

    fn write(&self, record: Option<Record>) -> Result<()> {
        match record {
            Some(record) => self.publish(self.job, record.line(&mut [0; RECORD])?.as_bytes()),
            None => remove(self.job.path),
        }
    }

    /// The record of a job queued now, or none where the machine's uptime
    /// cannot be read, since every time shown would be wrong.
    pub(crate) fn begin(&self, rollback: bool, reboots: bool) -> Option<Record> {
        let start = match uptime() {
            Ok(start) => start,
            Err(error) => {
                report(self.write(None).and(Err(error)));
                return None;
            }
        };
        let step = if rollback {
            Step::RollingBack
        } else {
            Step::Queued
        };
        let record = Record {
            step,
            start,
            reboots,
            beat: 0,
        };
        report(self.write(Some(record)));
        Some(record)
    }

    pub(crate) fn follow(&self, record: &mut Record, phase: &str) {
        let next = record.after(phase);
        if next != *record {
            *record = next;
            report(self.write(Some(next)));
        }
    }

    pub(crate) fn beat(&self, record: &mut Record) {
        record.beat = record.beat.wrapping_add(1);
        report(self.write(Some(*record)));
    }

    /// The job is over. What it left installed is published first, so no
    /// moment shows neither.
    pub(crate) fn end(&self, record: Option<Record>, end: End) {
        self.refresh();
        report(self.write(record.and_then(|record| record.ended(end))));
    }

    /// Before the service's first job: whether the job this boot last
    /// recorded was cut off by the service's own end. After a boot there is
    /// no record. An installation cut off once the update awaits its boot
    /// did install, which `status`, the job's, tells from an earlier update
    /// that waits; a restart that did not happen has nothing left to say.
    pub(crate) fn recover(&self, status: &str) -> bool {
        self.refresh();
        let path = Path::new(self.job.path);
        let Some(line) = present(path)
            .and_then(|found| {
                found
                    .then(|| super::admin::read(path, RECORD as u64))
                    .transpose()
            })
            .unwrap_or_else(|error| {
                report(Err(error));
                None
            })
        else {
            return false;
        };
        let installed =
            super::admin::read(Path::new(self.ready.path), RECORD as u64).is_ok_and(|ready| {
                ready.strip_suffix('\n').is_some_and(|id| {
                    status
                        .lines()
                        .any(|line| line.strip_prefix("deployment ") == Some(id))
                })
            });
        let step = match Record::step_of(&line) {
            Some(Step::Failed | Step::RollbackFailed | Step::RebootFailed) => return false,
            Some(Step::Installing) if installed => None,
            Some(Step::RollingBack) => Some(Step::RollbackFailed),
            Some(Step::Restarting | Step::RolledBack) | None => None,
            Some(_) => Some(Step::Failed),
        };
        report(self.write(step.map(|step| Record {
            step,
            start: 0,
            reboots: false,
            beat: 0,
        })));
        step.is_some()
    }

    /// Publish which installed deployment awaits its first boot, or that
    /// none does. Each installer calls this after its own transaction, one
    /// at a time, so the last to write has read what the last one left.
    pub(crate) fn refresh(&self) {
        report((|| {
            let lock = io(
                OpenOptions::new()
                    .write(true)
                    .create(true)
                    .truncate(false)
                    .mode(0o600)
                    .custom_flags(O_NOFOLLOW)
                    .open(self.lock),
                "open bar lease",
            )?;
            io(File::lock(&lock), "wait for bar lease")?;
            let waiting = self.waiting();
            match waiting {
                Ok(Some(id)) => {
                    let mut line = [0; RECORD];
                    let line = format_into(&mut line, format_args!("{id}\n"))
                        .map_err(|_| "deployment ID does not fit")?;
                    self.publish(self.ready, line.as_bytes())
                }
                Ok(None) => remove(self.ready.path),
                Err(error) => remove(self.ready.path).and(Err(error)),
            }
        })());
    }

    /// The deployment the next boot takes, when that is an installed one no
    /// boot has tried yet: `current` names another than the running
    /// deployment, and td-boot's attempt record for it is untouched. A
    /// deployment rolled back to booted well before and has no record.
    fn waiting(&self) -> Result<Option<String>> {
        // Live media has no selectors.
        if !present(Path::new(self.current))? {
            return Ok(None);
        }
        let next = super::admin::selector(Path::new(self.volume), CURRENT_SLOT)?;
        let running = super::admin::read(Path::new(self.running), 65)?;
        let running = running
            .strip_suffix('\n')
            .filter(|id| valid_digest(id.as_bytes()))
            .ok_or("invalid running deployment")?;
        let attempts = Path::new(self.attempts).join(&next);
        if next == running || !present(&attempts)? {
            return Ok(None);
        }
        let mut untouched = [0; 64];
        let untouched = format_into(
            &mut untouched,
            format_args!("td-boot-attempt-v1\nremaining {DEFAULT_BOOT_ATTEMPTS}\n"),
        )
        .map_err(|_| "boot attempt record does not fit")?;
        Ok((super::admin::read(&attempts, 64)? == untouched).then_some(next))
    }
}

fn remove(path: &str) -> Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        removed => io(removed, "remove bar record"),
    }
}

fn uptime() -> Result<u64> {
    let text = super::admin::read(Path::new(UPTIME), 64)?;
    let seconds = text
        .split_once('.')
        .and_then(|(seconds, _)| seconds.parse().ok())
        .ok_or("invalid machine uptime")?;
    Ok(seconds)
}

#[cfg(test)]
pub(crate) mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use crate::protocol::{ATTEMPTS_DIR, BOOT_DIR};
    use std::os::unix::fs::{symlink, MetadataExt};

    const RUNNING_ID: &str = "7a09a8c734d4b3c17f528e8efad3923a101ad31eed035c807f484e521d2cd481";
    pub(crate) const FIRST: &str =
        "3fa1667e7de0276b11f61fe44554e76427f58b485684507748f815f40d458a3b";
    const SECOND: &str = "08f59be2c8edcc7b0d2e91305b726784cd326a41e663c2ec47984d95b40d801e";

    /// A machine that booted `RUNNING_ID`, as td-boot's volume has it.
    pub(crate) struct Machine {
        scratch: crate::temp_dir::TempDir,
        pub(crate) bar: Bar,
    }

    impl Machine {
        pub(crate) fn new() -> Self {
            let scratch = crate::temp_dir::TempDir::new("bar-records").unwrap();
            let root = scratch.path();
            // The installed layout, under the scratch directory for /run.
            let at = |path: &str| -> &'static str {
                let path = root.join(path.strip_prefix("/run/").unwrap());
                path.to_str().unwrap().to_owned().leak()
            };
            let slot = |slot: Slot| Slot {
                path: at(slot.path),
                next: at(slot.next),
            };
            let bar = Bar {
                job: slot(INSTALLED.job),
                ready: slot(INSTALLED.ready),
                lock: at(INSTALLED.lock),
                group: fs::metadata(root).unwrap().gid(),
                volume: at(INSTALLED.volume),
                current: at(INSTALLED.current),
                attempts: at(INSTALLED.attempts),
                running: at(INSTALLED.running),
            };
            fs::create_dir(at(DIRECTORY)).unwrap();
            fs::create_dir_all(bar.attempts).unwrap();
            fs::write(bar.running, format!("{RUNNING_ID}\n")).unwrap();
            let machine = Self { scratch, bar };
            machine.select(RUNNING_ID);
            machine
        }

        fn select(&self, id: &str) {
            let current = self.bar.current;
            let _ = fs::remove_file(current);
            symlink(format!("../deployments/{id}"), current).unwrap();
        }

        fn attempts(&self, id: &str, text: &str) {
            fs::write(Path::new(self.bar.attempts).join(id), text).unwrap();
        }

        /// What td-boot's installation of `id` leaves.
        pub(crate) fn install(&self, id: &str) {
            self.attempts(id, "td-boot-attempt-v1\nremaining 3\n");
            self.select(id);
        }

        pub(crate) fn read(&self, name: &str) -> Option<String> {
            fs::read_to_string(self.scratch.path().join("td-update-status").join(name)).ok()
        }

        /// The job record's step.
        pub(crate) fn step(&self) -> Option<String> {
            let line = self.read("job")?;
            Some(line.split(' ').next().unwrap().to_owned())
        }
    }

    /// The lines the compositor's tests build to the same widths.
    #[test]
    fn a_record_is_one_exact_line_only_its_group_reads() {
        for (step, word) in STEPS {
            let record = Record {
                step: *step,
                start: 1000,
                reboots: false,
                beat: 3,
            };
            let mut storage = [0; RECORD];
            assert_eq!(
                record.line(&mut storage).unwrap(),
                format!("{word:<15} 00000000000000001000 stay   00000000000000000003\n")
            );
            let widest = Record {
                start: u64::MAX,
                reboots: true,
                beat: u64::MAX,
                ..record
            };
            let line = widest.line(&mut storage).unwrap();
            assert_eq!(line.len(), RECORD);
            assert_eq!(
                line,
                format!("{word:<15} 18446744073709551615 reboot 18446744073709551615\n")
            );
            assert_eq!(Record::step_of(line), Some(*step));
        }
        let machine = Machine::new();
        machine.bar.begin(false, true).unwrap();
        machine.install(FIRST);
        machine.bar.refresh();
        for name in ["job", "ready"] {
            let metadata =
                fs::metadata(machine.scratch.path().join("td-update-status").join(name)).unwrap();
            assert_eq!(metadata.len(), RECORD as u64);
            assert_eq!(metadata.mode() & 0o7777, 0o640);
            assert_eq!(metadata.gid(), machine.bar.group);
        }
        // The fixed paths are one directory and td-boot's own layout.
        let boot = Path::new(INSTALLED.volume).join(BOOT_DIR);
        assert_eq!(Path::new(INSTALLED.current), boot.join(CURRENT_SLOT));
        let attempts = Path::new(INSTALLED.volume).join(ATTEMPTS_DIR);
        assert_eq!(Path::new(INSTALLED.attempts), attempts);
        for path in [INSTALLED.job.path, INSTALLED.ready.next, INSTALLED.lock] {
            assert_eq!(Path::new(path).parent(), Some(Path::new(DIRECTORY)));
        }
    }

    /// Each phase the service records, by the exact words it records.
    #[test]
    fn the_bar_follows_the_phases_the_service_records() {
        let machine = Machine::new();
        let bar = &machine.bar;
        for (rollback, phases) in [
            (
                false,
                &[
                    ("fetching main", "fetching"),
                    ("building", "building"),
                    ("installing", "installing"),
                    ("installed", "installing"),
                    ("reboot requested", "restarting"),
                ][..],
            ),
            (
                false,
                &[
                    ("downloading signed release", "downloading"),
                    ("verifying signed release", "verifying"),
                    ("installing", "installing"),
                ],
            ),
            (
                true,
                &[
                    ("rolling back", "rolling-back"),
                    ("rolled back", "rolling-back"),
                    ("reboot requested", "rolled-back"),
                ],
            ),
        ] {
            let mut record = bar.begin(rollback, true).unwrap();
            let first = if rollback { "rolling-back" } else { "queued" };
            assert_eq!(machine.step().unwrap(), first);
            for (phase, step) in phases {
                bar.follow(&mut record, phase);
                assert_eq!(machine.step().unwrap(), *step, "{phase}");
            }
        }
        // Every one of them is a phase the service still records.
        let source = include_str!("admin.rs");
        for phase in [
            "fetching main",
            "downloading signed release",
            "verifying signed release",
            "building",
            "installing",
            "reboot requested",
        ] {
            assert!(source.contains(&format!("\"{phase}\",")), "{phase}");
        }
        let mut record = bar.begin(false, false).unwrap();
        let before = machine.read("job").unwrap();
        bar.beat(&mut record);
        let after = machine.read("job").unwrap();
        assert_eq!(before.get(..44), after.get(..44));
        assert_ne!(before, after);
    }

    /// What stays on the bar after each end, beside what is installed.
    #[test]
    fn an_ended_job_leaves_only_what_is_still_true() {
        for (rollback, phase, end, left) in [
            (false, "installed", End::Done, None),
            (false, "reboot requested", End::Done, Some("restarting")),
            (false, "building", End::Failed, Some("failed")),
            (false, "building", End::Cancelled, None),
            (
                false,
                "reboot requested",
                End::Failed,
                Some("reboot-failed"),
            ),
            (true, "rolled back", End::Done, None),
            (true, "reboot requested", End::Done, Some("rolled-back")),
            (true, "rolling back", End::Failed, Some("rollback-failed")),
            (true, "rolling back", End::Cancelled, None),
            (true, "reboot requested", End::Failed, Some("reboot-failed")),
        ] {
            let machine = Machine::new();
            let mut record = machine.bar.begin(rollback, true).unwrap();
            machine.bar.follow(&mut record, phase);
            machine.bar.end(Some(record), end);
            assert_eq!(machine.step().as_deref(), left, "{phase} {end:?}");
            assert_eq!(machine.read("ready"), None);
        }
        // The installation is published by the job's own end.
        let machine = Machine::new();
        let mut record = machine.bar.begin(false, false).unwrap();
        machine.bar.follow(&mut record, "installing");
        machine.install(FIRST);
        machine.bar.end(Some(record), End::Done);
        assert_eq!(machine.step(), None);
        assert_eq!(machine.read("ready").unwrap(), format!("{FIRST}\n"));
        // A later failure leaves it waiting.
        let record = machine.bar.begin(false, false);
        machine.bar.end(record, End::Failed);
        assert_eq!(machine.step().unwrap(), "failed");
        assert_eq!(machine.read("ready").unwrap(), format!("{FIRST}\n"));
    }

    /// Ready is what the next boot starts and none has tried, whoever
    /// installed it.
    #[test]
    fn only_an_untried_next_deployment_is_ready() {
        let machine = Machine::new();
        let ready = || {
            machine.bar.refresh();
            machine.read("ready").map(|line| line.trim_end().to_owned())
        };
        assert_eq!(ready(), None, "the running one is current");
        machine.install(FIRST);
        assert_eq!(ready().as_deref(), Some(FIRST));
        machine.install(SECOND);
        assert_eq!(ready().as_deref(), Some(SECOND), "over a waiting one");
        // A rollback of it, and one to a deployment that booted before.
        machine.select(RUNNING_ID);
        assert_eq!(ready(), None);
        fs::remove_file(Path::new(machine.bar.attempts).join(FIRST)).unwrap();
        machine.select(FIRST);
        assert_eq!(ready(), None);
        // Tried already, or a record td-boot would not take.
        for text in [
            "td-boot-attempt-v1\nremaining 2\n",
            "td-boot-attempt-v1\nremaining 0\n",
            "td-boot-attempt-v1\nremaining 3",
            "",
        ] {
            machine.attempts(FIRST, text);
            assert_eq!(ready(), None, "{text:?}");
        }
        // Its first boot, pending until it proves itself.
        machine.install(FIRST);
        assert!(ready().is_some());
        fs::write(machine.bar.running, format!("{FIRST}\n")).unwrap();
        assert_eq!(ready(), None);
        // What runs or what is next being unreadable says nothing is ready.
        machine.install(SECOND);
        assert!(ready().is_some());
        fs::write(machine.bar.running, "unknown\n").unwrap();
        assert_eq!(ready(), None);
        fs::write(machine.bar.running, format!("{RUNNING_ID}\n")).unwrap();
        assert!(ready().is_some());
        fs::remove_file(machine.bar.current).unwrap();
        assert_eq!(ready(), None);
    }

    /// The service restarting in one boot, and the first start after one.
    #[test]
    fn a_restarted_service_settles_what_it_left() {
        for (step, ready, deployment, left) in [
            ("queued", None, None, Some("failed")),
            ("building", None, None, Some("failed")),
            ("building", Some(FIRST), None, Some("failed")),
            ("installing", None, Some(FIRST), Some("failed")),
            // Published before the service ended: it is the ready record's.
            ("installing", Some(FIRST), Some(FIRST), None),
            // The one that waits is an earlier job's; this one was cut off.
            ("installing", Some(FIRST), Some(SECOND), Some("failed")),
            ("installing", Some(FIRST), None, Some("failed")),
            ("restarting", Some(FIRST), Some(FIRST), None),
            ("rolled-back", None, None, None),
            ("rolling-back", None, None, Some("rollback-failed")),
            ("nonsense", None, None, None),
        ] {
            let machine = Machine::new();
            if let Some(id) = ready {
                machine.install(id);
            }
            // As the service finds the job's status after its restart.
            let detail = deployment.map(|id| format!("commit 1\ndeployment {id}\nreboot false\n"));
            let status = format!("job 7: phase\n{}", detail.unwrap_or_default());
            let line = format!("{step:<15} {:020} {:<6} {:020}\n", 5, "stay", 9);
            fs::write(machine.bar.job.path, line).unwrap();
            let case = format!("{step} {deployment:?}");
            assert_eq!(machine.bar.recover(&status), left.is_some(), "{case}");
            assert_eq!(machine.step().as_deref(), left, "{case}");
            assert_eq!(machine.read("ready").is_some(), ready.is_some(), "{case}");
            // Once settled, another restart changes nothing.
            assert!(!machine.bar.recover(&status));
            assert_eq!(machine.step().as_deref(), left);
        }
        // A boot empties /run, and the disk alone says what waits.
        let machine = Machine::new();
        assert!(!machine.bar.recover(""));
        assert_eq!((machine.step(), machine.read("ready")), (None, None));
        machine.install(FIRST);
        assert!(!machine.bar.recover(""));
        assert_eq!(machine.read("ready").unwrap(), format!("{FIRST}\n"));
    }

    /// Records that cannot be written fail alone.
    #[test]
    fn an_unwritable_directory_costs_no_job() {
        let machine = Machine::new();
        fs::remove_dir_all(machine.scratch.path().join("td-update-status")).unwrap();
        let mut record = machine.bar.begin(false, false).unwrap();
        machine.bar.follow(&mut record, "building");
        machine.bar.beat(&mut record);
        machine.bar.end(Some(record), End::Done);
        assert!(!machine.bar.recover(""));
    }

    /// The attempt record this compares with is the one td-boot writes.
    #[test]
    fn the_untouched_attempt_record_is_td_boots() {
        let source = include_str!("../../td-boot/src/main.rs");
        assert!(source.contains("const ATTEMPT_HEADER: &[u8] = b\"td-boot-attempt-v1\";"));
        assert!(source.contains("writeln!(file, \"\\nremaining {remaining}\")?;"));
        assert!(source
            .contains("write_attempt_state(root, current, protocol::DEFAULT_BOOT_ATTEMPTS)?;"));
        assert_eq!(DEFAULT_BOOT_ATTEMPTS, 3);
    }
}
