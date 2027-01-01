//! The root side: the boot oneshot, the consented `apply`, and the status
//! they publish for unprivileged readers. The kernel ends no mount early,
//! so both stop waiting for a slow one and never stop it.

use crate::probe::{self, Found};
use crate::raw::told;
use crate::setting::{Change, Kind, Mode};
use crate::table::{Row, Table, MAX_BYTES};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use td_fs::HeldLock;

const NOFOLLOW: i32 = 0x20000;
const NONBLOCK: i32 = 0x800;
const STATE: &str = "/var/lib/td/volumes";
const RUN: &str = "/run/td-disks";
const MNT: &str = "/mnt";
const MOUNTS: &str = "/proc/self/mounts";
use td_disks_model::table::Mounts;
const MAX_STATUS: u64 = 64 << 10;
/// From its start until `apply` answers, whether or not the mount is done:
/// td-authd ends it after sixty seconds, and a person waits at the prompt.
const ANSWER: Duration = Duration::from_secs(45);
/// How long the boot waits for each volume. A mount reads about one block
/// for every GiB in use, some 10 ms each on a hard disk, so 100 TB take
/// some seventeen minutes; replaying a log after a crash comes on top.
const BOOT: Duration = Duration::from_secs(30 * 60);
/// What a row's status says until its mount ends.
const MOUNTING: &str = "mounting";
const MOUNTED: &str = "mounted";
/// What it says if another filesystem, mode or set of disks is there.
const UNLIKE: &str = "mounted, but not as asked: ";

/// Where the root side reads and writes; tests point it at a tree.
pub struct Places {
    pub state: PathBuf,
    pub run: PathBuf,
    pub mnt: PathBuf,
    pub sys: PathBuf,
    pub dev: PathBuf,
    pub mounts: PathBuf,
    pub mount: PathBuf,
    pub umount: PathBuf,
    pub mkfs: PathBuf,
    /// The owner every state directory must have.
    pub owner: u32,
}

impl Places {
    pub fn system() -> Self {
        Self {
            state: STATE.into(),
            run: RUN.into(),
            mnt: MNT.into(),
            sys: "/sys/class/block".into(),
            dev: "/dev".into(),
            mounts: MOUNTS.into(),
            mount: "/bin/mount".into(),
            umount: "/bin/umount".into(),
            mkfs: "/bin/mkfs.btrfs".into(),
            owner: 0,
        }
    }
}

fn trusted(path: &Path, owner: u32) -> Result<(), String> {
    let meta = fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 {
        return Err(format!(
            "untrusted volume-state directory {}",
            path.display()
        ));
    }
    Ok(())
}

pub(crate) fn ensure_dir(path: &Path, owner: u32) -> Result<(), String> {
    match fs::DirBuilder::new().mode(0o755).create(path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    trusted(path, owner)
}

/// The exclusive state lock; held for every table read that writes, and by
/// each mount or unmount until it ends. Unlocked on drop, as a child another
/// thread is starting can still hold a copy of the descriptor.
#[must_use = "dropping the guard releases the lock at once"]
pub struct Locked {
    lock: HeldLock,
}

pub fn lock(places: &Places) -> Result<Locked, String> {
    if let Some(parent) = places.state.parent() {
        trusted(parent, places.owner)?;
    }
    ensure_dir(&places.state, places.owner)?;
    ensure_dir(&places.run, places.owner)?;
    // Not beside the table: a mount that outlasts the services would keep
    // `/var` from being unmounted.
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(places.run.join("lock"))
        .map_err(|e| format!("volume lock: {e}"))?;
    let meta = lock.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != places.owner || meta.mode() & 0o077 != 0 {
        return Err("invalid volume lock".into());
    }
    lock.try_lock().map_err(|e| {
        format!("volume management is busy, perhaps with a slow mount; see td-disks status: {e}")
    })?;
    Ok(Locked {
        lock: HeldLock::new(lock),
    })
}

/// The saved table; absent is empty, anything untrusted refuses.
pub fn read_table(places: &Places, _locked: &Locked) -> Result<Table, String> {
    let path = places.state.join("table");
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(NOFOLLOW | NONBLOCK)
        .open(&path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Table::default()),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file()
        || meta.uid() != places.owner
        || meta.mode() & 0o022 != 0
        || meta.len() > MAX_BYTES as u64
    {
        return Err("volume table is not a bounded root-owned file".into());
    }
    let mut text = String::new();
    file.take(MAX_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|e| format!("volume table: {e}"))?;
    Table::parse(&text)
}

fn write_table(places: &Places, _locked: &Locked, table: &Table) -> Result<(), String> {
    td_fs::replace(
        &places.state.join("table"),
        table.format().as_bytes(),
        0o644,
    )
    .map_err(|e| format!("save the volume table: {e}"))
}

fn mounted_at(mounts: &Mounts, target: &Path) -> bool {
    mounts.iter().any(|(_, at)| Path::new(at) == target)
}

/// Filesystems a mount already uses through any of their members, so a
/// second mount of the td volume or of an attached disk is never made.
pub(crate) fn in_use<'a>(
    found: &'a [Found],
    mounts: &'a Mounts,
) -> impl Iterator<Item = &'a Found> + 'a {
    found.iter().filter(move |member| {
        mounts
            .iter()
            .any(|(source, _)| Path::new(source) == member.device)
    })
}

pub(crate) fn run(program: &Path, args: &[&str]) -> Result<(), String> {
    let output = Command::new(program)
        .args(args)
        .output()
        .map_err(|e| format!("{}: {e}", program.display()))?;
    if output.status.success() {
        return Ok(());
    }
    let why = String::from_utf8_lossy(&output.stderr);
    Err(format!(
        "{} {}: {}",
        program.display(),
        args.join(" "),
        why.trim_end()
    ))
}

/// Start a mount or an unmount. It holds the lock until it ends, also when
/// td-disks ends first.
fn start(
    program: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    locked: &Locked,
) -> Result<Child, String> {
    let failed = |e| told(format_args!("{}: {e}", program.display()));
    let lock = locked.lock.try_clone().map_err(failed)?;
    Command::new(program)
        .args(args)
        .stdin(lock)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(failed)
}

/// How a started child ended, if it did.
fn ended(child: &mut Child) -> Option<Result<(), String>> {
    match child.try_wait() {
        Ok(None) => None,
        Ok(Some(status)) if status.success() => Some(Ok(())),
        Ok(Some(_)) => {
            let mut why = String::new();
            if let Some(stderr) = child.stderr.take() {
                let _ = stderr.take(4096).read_to_string(&mut why);
            }
            Some(Err(why.trim_end().into()))
        }
        Err(e) => Some(Err(told(format_args!("{e}")))),
    }
}

/// Run a change's mount or unmount: whether it ended by `until`, or how it
/// failed.
fn finish(
    program: &Path,
    args: impl IntoIterator<Item = impl AsRef<OsStr>>,
    locked: &Locked,
    until: Instant,
) -> Result<bool, String> {
    let mut child = start(program, args, locked)?;
    loop {
        if let Some(end) = ended(&mut child) {
            return end.map(|()| true);
        }
        if Instant::now() >= until {
            return Ok(false);
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A private tmpfs over the image's empty, read-only `/mnt`, once.
fn mount_root(places: &Places, mounts: &Mounts) -> Result<(), String> {
    if mounted_at(mounts, &places.mnt) {
        return Ok(());
    }
    run(
        &places.mount,
        &[
            "-t",
            "tmpfs",
            "-o",
            "nodev,nosuid,noexec,mode=0755,size=64k",
            "tdvolumes",
            &places.mnt.to_string_lossy(),
        ],
    )
}

fn target(places: &Places, row: &Row) -> PathBuf {
    places.mnt.join(&row.name)
}

/// The `mount` operands for `row` over its complete member set.
pub fn mount_args(row: &Row, members: &[&Found], target: &Path) -> Option<Vec<String>> {
    let first = members.first()?;
    let mut options = String::from(row.mode.flags());
    if row.kind == Kind::Btrfs {
        for member in members {
            options.push_str(",device=");
            options.push_str(&member.device.to_string_lossy());
        }
    }
    Some(vec![
        "-t".into(),
        row.kind.word().into(),
        "-o".into(),
        options,
        first.device.to_string_lossy().into_owned(),
        target.to_string_lossy().into_owned(),
    ])
}

/// Whether what is mounted at `at` is `row`'s filesystem, whose devices are
/// `members`, and in its mode. A volume's path needs no escape in the
/// kernel's table.
fn as_asked(places: &Places, row: &Row, members: &[&Found], at: &Path) -> Result<(), String> {
    let a = td_alloc::Alloc::UNLIMITED;
    let text = crate::mount_text(&places.mounts, Vec::new(), &a)
        .map_err(|e| told(format_args!("{}: {e}", places.mounts.display())))?;
    // The last mount covers any before it.
    let (source, mut fields) = text
        .lines()
        .rev()
        .find_map(|line| {
            let mut fields = line.split(' ');
            let source = Path::new(fields.next()?);
            (Path::new(fields.next()?) == at).then_some((source, fields))
        })
        .ok_or("no longer mounted")?;
    let kind = fields.next();
    let options = fields.next().unwrap_or_default();
    let has = |flag| options.split(',').any(|option| option == flag);
    if !members.iter().any(|m| m.device == source) || kind != Some(row.kind.word()) {
        return Err(told(format_args!(
            "another filesystem is mounted at {}",
            at.display()
        )));
    }
    if !row.mode.flags().split(',').all(has) || has("noexec") != (row.mode == Mode::Data) {
        return Err(told(format_args!(
            "it is mounted at {} in another mode",
            at.display()
        )));
    }
    Ok(())
}

/// How to mount one row's filesystem, unless just that is mounted there, or
/// why not. This only reads.
fn mountable(
    places: &Places,
    row: &Row,
    found: &[Found],
    mounts: &Mounts,
) -> Result<Option<Vec<String>>, String> {
    let at = target(places, row);
    let (members, complete) = probe::members(found, row.uuid, row.kind);
    if members.is_empty() {
        if found.iter().any(|member| member.uuid == row.uuid) {
            return Err(format!("attached, but not as {}", row.kind.word()));
        }
        return Err("absent".into());
    }
    if !complete {
        return Err("incomplete: not every member device is attached".into());
    }
    if mounted_at(mounts, &at) {
        return as_asked(places, row, &members, &at).map(|()| None);
    }
    let there = mounts.iter().find(|(source, _)| {
        let device = Path::new(source);
        members.iter().any(|member| member.device == device)
    });
    if let Some((_, there)) = there {
        return Err(told(format_args!("already mounted at {there}")));
    }
    mount_args(row, &members, &at)
        .map(Some)
        .ok_or("no member".into())
}

/// The directory a volume is mounted on.
fn make_target(places: &Places, at: &Path, mounts: &Mounts) -> Result<(), String> {
    mount_root(places, mounts)?;
    match fs::DirBuilder::new().mode(0o755).create(at) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if !fs::symlink_metadata(at).is_ok_and(|m| m.is_dir()) {
                return Err(format!("{} is not a directory", at.display()));
            }
        }
        Err(e) => return Err(format!("{}: {e}", at.display())),
    }
    Ok(())
}

fn status_file(places: &Places) -> PathBuf {
    places.run.join("status")
}

/// Publish what was found and what each row became, for `status`, with a
/// refused change last.
fn publish<'a>(
    places: &Places,
    table: &Table,
    found: &[Found],
    lines: &[String],
    notes: impl IntoIterator<Item = &'a String>,
) {
    let mut text = String::from("volumes:\n");
    for (row, line) in table.rows.iter().zip(lines) {
        text.push_str(&format!(
            "  {} {} {} {} -> /mnt/{}: {line}\n",
            row.name,
            row.uuid,
            row.kind.word(),
            row.mode.word(),
            row.name
        ));
    }
    if table.rows.is_empty() {
        text.push_str("  none\n");
    }
    text.push_str("filesystems found:\n");
    for member in found {
        text.push_str(&format!(
            "  {} {} {}{}\n",
            member.device.display(),
            member.kind.word(),
            member.uuid,
            member
                .member
                .map(|(id, count)| format!(" device {id} of {count}"))
                .unwrap_or_default()
        ));
    }
    for note in notes {
        text.push_str(&format!("note: {note}\n"));
    }
    let written = ensure_dir(&places.run, places.owner).and_then(|()| {
        td_fs::replace(&status_file(places), text.as_bytes(), 0o644).map_err(|e| e.to_string())
    });
    if let Err(error) = written {
        let _ = writeln!(std::io::stderr(), "td-disks: status not published: {error}");
    }
}

/// Mount every row at once, so that a slow one holds up no other, and wait
/// up to `patience` for each. What still mounts then goes on.
fn settle(
    places: &Places,
    table: &Table,
    found: &[Found],
    notes: &[String],
    locked: Locked,
    patience: Duration,
) -> Result<Vec<String>, String> {
    let mut lines = Vec::new();
    let a = td_alloc::Alloc::UNLIMITED;
    let mut running =
        td_alloc::with_capacity_in(&a, table.rows.len()).map_err(|_| String::new())?;
    let mut failed = false;
    for (index, row) in table.rows.iter().enumerate() {
        let started = crate::mounts(&places.mounts, Vec::new()).and_then(|mounts| {
            let Some(args) = mountable(places, row, found, &mounts)? else {
                return Ok(None);
            };
            make_target(places, &target(places, row), &mounts)?;
            start(&places.mount, &args, &locked).map(Some)
        });
        lines.push(match started {
            Ok(None) => "mounted".into(),
            Ok(Some(child)) => {
                // Its room is there.
                let _ = td_alloc::push_in(&a, &mut running, (index, row, child));
                MOUNTING.into()
            }
            Err(why) => {
                failed = true;
                format!("not mounted: {why}")
            }
        });
    }
    publish(places, table, found, &lines, notes);
    let until = Instant::now() + patience;
    while !running.is_empty() && Instant::now() < until {
        let before = running.len();
        running.retain_mut(|(index, row, child)| {
            let Some(end) = ended(child) else {
                return true;
            };
            if let Some(line) = lines.get_mut(*index) {
                *line = match end {
                    Ok(()) => "mounted".into(),
                    Err(why) => {
                        failed = true;
                        let _ = fs::remove_dir(target(places, row));
                        told(format_args!("not mounted: {why}"))
                    }
                };
            }
            false
        });
        if running.len() != before {
            publish(places, table, found, &lines, notes);
        } else {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    if !running.is_empty() {
        locked.lock.hand_off();
        return Err(told(format_args!(
            "some volumes still mount after {} minutes; see td-disks status",
            patience.as_secs() / 60
        )));
    }
    if failed {
        return Err("some volumes were not mounted; see td-disks status".into());
    }
    Ok(lines)
}

/// The boot oneshot: mount every complete, unused volume in the table.
pub fn mount_all(places: &Places) -> Result<(), String> {
    let locked = lock(places)?;
    let table = match read_table(places, &locked) {
        Ok(table) => table,
        Err(error) => {
            publish(
                places,
                &Table::default(),
                &[],
                &[],
                std::slice::from_ref(&error),
            );
            return Err(error);
        }
    };
    let (found, notes) = probe::scan(&places.sys, &places.dev);
    let lines = settle(places, &table, &found, &notes, locked, BOOT)?;
    for (row, line) in table.rows.iter().zip(lines) {
        let _ = writeln!(std::io::stdout(), "td-disks: {}: {line}", row.name);
    }
    Ok(())
}

/// The consented change: recheck it against what is attached, mount or
/// unmount that one volume, and only then save the table. A refusal
/// changes nothing but the status, which says why.
pub fn apply(places: &Places, change: &Change) -> Result<(), String> {
    let until = Instant::now() + ANSWER;
    let (found, notes) = probe::scan(&places.sys, &places.dev);
    apply_found(places, change, &found, &notes, until)
}

/// Whether `change` adds a volume that the table has just so: its mount
/// failed or was stopped, or its disks were away, and it is tried again.
fn again(table: &Table, change: &Change) -> bool {
    let Change::Add {
        name,
        uuid,
        kind,
        mode,
    } = change
    else {
        return false;
    };
    table
        .get(name)
        .is_some_and(|row| row.uuid == *uuid && row.kind == *kind && row.mode == *mode)
}

/// What a change does to the mounts.
enum Step {
    Mount(Vec<String>),
    /// Unmount what is mounted, if anything is, and drop the directory.
    Release {
        mounted: bool,
    },
    /// The volume is mounted as asked.
    Nothing,
}

/// A change as decided, before any of it is done.
struct Plan {
    step: Step,
    at: PathBuf,
    mounts: Mounts,
    /// The table to save after the step, unless it is right already.
    next: Option<Table>,
}

/// What `change` takes, or why it is refused. This only reads.
fn decide(
    places: &Places,
    change: &Change,
    (table, again): (&Table, bool),
    found: &[Found],
) -> Result<Plan, String> {
    let next = if again {
        None
    } else {
        Some(table.changed(change)?)
    };
    let add = matches!(change, Change::Add { .. });
    let holder = next.as_ref().filter(|_| add).unwrap_or(table);
    let row = holder.get(change.name()).ok_or("no such volume")?;
    let at = target(places, row);
    let mounts = crate::mounts(&places.mounts, Vec::new())?;
    let step = if !add {
        Step::Release {
            mounted: mounted_at(&mounts, &at),
        }
    } else {
        mountable(places, row, found, &mounts)?.map_or(Step::Nothing, Step::Mount)
    };
    Ok(Plan {
        step,
        at,
        mounts,
        next,
    })
}

/// Do what was decided. `running` tells whether the mount or unmount goes
/// on. A mount that crashes the kernel is never saved, so no boot repeats
/// it. A failed save takes back a mount that this call made, and no other.
fn carry_out(
    places: &Places,
    plan: &Plan,
    (locked, until): (&Locked, Instant),
    running: &mut bool,
) -> Result<(), String> {
    let at = &plan.at;
    let mut made = false;
    match &plan.step {
        Step::Mount(args) => {
            make_target(places, at, &plan.mounts)?;
            made = finish(&places.mount, args, locked, until)
                .inspect_err(|_| drop(fs::remove_dir(at)))?;
            *running = !made;
        }
        Step::Release { mounted } => {
            if *mounted {
                *running = !finish(&places.umount, [at], locked, until)
                    .map_err(|why| told(format_args!("it stays mounted: {why}")))?;
            }
            let _ = fs::remove_dir(at);
        }
        Step::Nothing => {}
    }
    let Some(next) = &plan.next else {
        return Ok(());
    };
    write_table(places, locked, next).inspect_err(|_| {
        if made {
            let _ = run(&places.umount, &[&at.to_string_lossy()]);
            let _ = fs::remove_dir(at);
        }
    })
}

/// `apply` over the members a scan found, answering by `until`.
fn apply_found(
    places: &Places,
    change: &Change,
    found: &[Found],
    notes: &[String],
    until: Instant,
) -> Result<(), String> {
    let locked = lock(places)?;
    let table = read_table(places, &locked)?;
    apply_to(places, change, (locked, &table), (found, notes), until)
}

/// `apply` to the saved `table`: decide, do it and publish what came of it
/// (DESIGN.md, "Changing the table", has every case).
fn apply_to(
    places: &Places,
    change: &Change,
    (locked, table): (Locked, &Table),
    scanned: (&[Found], &[String]),
    until: Instant,
) -> Result<(), String> {
    let name = change.name();
    let again = again(table, change);
    // The one look at the time, before anything is done: td-authd would end
    // td-disks before it could save what it starts now.
    let late = Instant::now() >= until;
    let mut running = false;
    let done = if late {
        Err("the disks took too long to answer; nothing was changed, try again".into())
    } else {
        decide(places, change, (table, again), scanned.0).and_then(|plan| {
            if again && matches!(plan.step, Step::Mount(_)) {
                // The row is saved: whatever ends td-disks, the status holds.
                report(places, table, scanned, Some((name, Now::Mounts)), None);
            }
            carry_out(places, &plan, (&locked, until), &mut running).map(|()| plan.next)
        })
    };
    let done = match done {
        Ok(next) => {
            let now = if running { Now::Mounts } else { Now::Done };
            let next = next.as_ref().unwrap_or(table);
            report(places, next, scanned, Some((name, now)), None);
            Ok(())
        }
        Err(why) => {
            // Only the same add again learned anything about a saved row.
            let now = (again && !late).then_some((name, Now::Refused(&why)));
            let what = match change {
                Change::Add { .. } if again => "mounted",
                Change::Add { .. } => "added",
                Change::Remove { .. } => "removed",
            };
            let note = told(format_args!("{name} was not {what}: {why}"));
            report(places, table, scanned, now, Some(&note));
            Err(note)
        }
    };
    if running {
        locked.lock.hand_off();
    }
    done
}

/// What a change came to for its row.
#[derive(Clone, Copy)]
enum Now<'a> {
    Done,
    Mounts,
    Refused(&'a str),
}

/// Publish the rows: the changed one as `now` says, and every other as the
/// status has it. A mount table that cannot be read only leaves the status
/// less precise.
fn report(
    places: &Places,
    table: &Table,
    (found, notes): (&[Found], &[String]),
    now: Option<(&str, Now<'_>)>,
    refused: Option<&String>,
) {
    let mounts = crate::mounts(&places.mounts, Vec::new());
    let before = status(places).unwrap_or_default();
    let lines: Vec<String> = table
        .rows
        .iter()
        .map(|row| {
            let now = now
                .filter(|(name, _)| *name == row.name)
                .map(|(_, now)| now);
            let there = mounts
                .as_ref()
                .map(|mounts| mounted_at(mounts, &target(places, row)));
            let (state, why) = match (there, now) {
                (Ok(false) | Err(_), Some(Now::Mounts)) => (MOUNTING, ""),
                (Err(_), _) => ("unknown: the mount table could not be read", ""),
                (Ok(true), Some(Now::Refused(why))) => (UNLIKE, why),
                (Ok(false), Some(Now::Refused(why))) => ("not mounted: ", why),
                (Ok(there), None) => {
                    let plain = if there { MOUNTED } else { "not mounted" };
                    let last = before
                        .lines()
                        .filter_map(row_state)
                        .find(|(name, state)| *name == row.name && state.starts_with(plain));
                    (last.map_or(plain, |(_, state)| state), "")
                }
                (Ok(true), _) => (MOUNTED, ""),
                (Ok(false), _) => ("not mounted", ""),
            };
            told(format_args!("{state}{why}"))
        })
        .collect();
    publish(places, table, found, &lines, notes.iter().chain(refused));
}

/// The name and the state in a volume's status line.
fn row_state(line: &str) -> Option<(&str, &str)> {
    let (row, state) = line.strip_prefix("  ")?.split_once(": ")?;
    Some((row.split_once(' ')?.0, state))
}

/// Whether the status in `text` says that `name` still mounts.
pub fn still_mounting(text: &str, name: &str) -> bool {
    text.lines()
        .any(|line| row_state(line) == Some((name, MOUNTING)))
}
/// Why the status in `text` says that the last change, to `name`, was
/// refused.
pub fn refusal<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    text.lines()
        .filter_map(|line| line.strip_prefix("note: "))
        .find(|note| {
            note.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with(" was not "))
        })
}

/// Tells one published status from the next, which is a new file.
pub fn published(places: &Places) -> Option<(u64, i64, i64)> {
    let meta = fs::metadata(status_file(places)).ok()?;
    Some((meta.ino(), meta.mtime(), meta.mtime_nsec()))
}

/// The last published status, readable by anyone. What a mount or unmount
/// that ended since then came to is read from the mount table.
pub fn status(places: &Places) -> Result<String, String> {
    let path = status_file(places);
    let mut text = String::new();
    File::open(&path)
        .and_then(|file| file.take(MAX_STATUS).read_to_string(&mut text))
        .map_err(|e| format!("{}: {e} (the volumes service has not run)", path.display()))?;
    let Ok(mounts) = crate::mounts(&places.mounts, Vec::new()) else {
        return Ok(text);
    };
    let a = td_alloc::Alloc::UNLIMITED;
    let mut told = String::new();
    for line in text.lines() {
        let now = row_state(line).and_then(|(name, state)| {
            let there = mounted_at(&mounts, &places.mnt.join(name));
            let now = match state {
                MOUNTING if there => "mounted\n",
                _ if there => return None,
                _ if state == MOUNTED || state.starts_with(UNLIKE) => "not mounted\n",
                _ => return None,
            };
            Some((line.strip_suffix(state)?, now))
        });
        let (line, end) = now.unwrap_or((line, "\n"));
        for part in [line, end] {
            td_alloc::push_str_in(&a, &mut told, part).map_err(|_| String::new())?;
        }
    }
    Ok(told)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use crate::setting::{Mode, Uuid};
    use std::os::unix::fs::PermissionsExt;

    fn places(root: &Path) -> Places {
        let state_parent = root.join("var-lib-td");
        fs::create_dir(&state_parent).unwrap();
        fs::set_permissions(&state_parent, fs::Permissions::from_mode(0o755)).unwrap();
        Places {
            state: state_parent.join("volumes"),
            run: root.join("run"),
            mnt: root.join("mnt"),
            sys: root.join("sys"),
            dev: root.join("dev"),
            mounts: root.join("mounts"),
            mount: "/nonexistent/mount".into(),
            umount: "/nonexistent/umount".into(),
            mkfs: "/nonexistent/mkfs".into(),
            owner: fs::metadata(root).unwrap().uid(),
        }
    }

    #[test]
    fn state_is_locked_exclusively_and_untrusted_tables_refuse() {
        let dir = td_fs::TempDir::new("td-disks-state").unwrap();
        let places = places(dir.path());
        let locked = lock(&places).unwrap();
        assert!(lock(&places).is_err(), "a second holder is refused");
        // As a child that has not exec'd yet does.
        let copy = locked.lock.try_clone().unwrap();
        assert_eq!(read_table(&places, &locked).unwrap(), Table::default());
        let table =
            Table::parse("td-volumes-v1\nbackup 3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10 btrfs data\n")
                .unwrap();
        write_table(&places, &locked, &table).unwrap();
        assert_eq!(read_table(&places, &locked).unwrap(), table);
        let path = places.state.join("table");
        fs::set_permissions(&path, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(read_table(&places, &locked).is_err(), "world-writable");
        fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink("/etc/hostname", &path).unwrap();
        assert!(
            read_table(&places, &locked).is_err(),
            "a symlink is refused"
        );
        drop(locked);
        assert!(lock(&places).is_ok(), "a copy of the descriptor held it");
        drop(copy);
        fs::set_permissions(&places.state, fs::Permissions::from_mode(0o777)).unwrap();
        assert!(
            lock(&places).is_err(),
            "a writable state directory is refused"
        );
    }

    #[test]
    fn btrfs_mounts_name_every_member_and_modes_set_their_flags() {
        let row = Row {
            name: "backup".into(),
            uuid: Uuid([1; 16]),
            kind: Kind::Btrfs,
            mode: Mode::Data,
        };
        let member = |device: &str, id| Found {
            device: device.into(),
            uuid: Uuid([1; 16]),
            kind: Kind::Btrfs,
            member: Some((id, 2)),
        };
        let (a, b) = (member("/dev/sda", 1), member("/dev/sdb", 2));
        let args = mount_args(&row, &[&a, &b], Path::new("/mnt/backup")).unwrap();
        assert_eq!(
            args,
            [
                "-t",
                "btrfs",
                "-o",
                "nodev,nosuid,noexec,device=/dev/sda,device=/dev/sdb",
                "/dev/sda",
                "/mnt/backup"
            ]
        );
        let ext = Row {
            kind: Kind::Ext4,
            mode: Mode::Exec,
            ..row
        };
        let c = Found {
            kind: Kind::Ext4,
            member: None,
            ..member("/dev/nvme1n1p2", 1)
        };
        let args = mount_args(&ext, &[&c], Path::new("/mnt/old")).unwrap();
        assert_eq!(args[3], "nodev,nosuid");
        assert!(mount_args(&ext, &[], Path::new("/mnt/old")).is_none());
    }

    const UUID: &str = "3f1c2a4e-9b7d-4c21-8e55-0d6a7b8c9e10";

    fn backup(kind: Kind, device: &str) -> Found {
        Found {
            device: device.into(),
            uuid: Uuid::parse(UUID).unwrap(),
            kind,
            member: (kind == Kind::Btrfs).then_some((1, 1)),
        }
    }

    fn saved(places: &Places) -> Option<String> {
        fs::read_to_string(places.state.join("table")).ok()
    }

    #[test]
    fn a_refused_add_saves_nothing_and_leaves_no_mount_point() {
        let dir = td_fs::TempDir::new("td-disks-add").unwrap();
        let places = places(dir.path());
        fs::create_dir(&places.mnt).unwrap();
        fs::write(
            &places.mounts,
            format!(
                "/dev/nvme0n1p3 / btrfs rw 0 0\ntdvolumes {} tmpfs rw 0 0\n",
                places.mnt.display()
            ),
        )
        .unwrap();
        let add = Change::decode(&format!("add backup {UUID} btrfs data")).unwrap();
        let absent = apply_found(&places, &add, &[], &[], soon()).unwrap_err();
        assert_eq!(absent, "backup was not added: absent");
        let told = status(&places).unwrap();
        assert_eq!(refusal(&told, "backup"), Some(absent.as_str()));
        assert_eq!(refusal(&told, "back"), None);
        let ext4 = [backup(Kind::Ext4, "/dev/sdb")];
        let kind = apply_found(&places, &add, &ext4, &[], soon()).unwrap_err();
        assert!(kind.contains("not as btrfs"), "{kind}");
        let root = [backup(Kind::Btrfs, "/dev/nvme0n1p3")];
        let used = apply_found(&places, &add, &root, &[], soon()).unwrap_err();
        assert!(used.contains("already mounted"), "{used}");
        let array = [backup(Kind::Btrfs, "/dev/sda")];
        assert_eq!(saved(&places), None);
        // The mount itself fails: the table is not saved, /mnt/backup goes.
        assert!(apply_found(&places, &add, &array, &[], soon()).is_err());
        assert_eq!(saved(&places), None);
        assert!(!places.mnt.join("backup").exists());
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(30)
    }

    /// A program that does what `body` says for a mount or an unmount. `cp`
    /// writes it: a child of another test that has its descriptor still
    /// open for writing would keep it from running.
    fn program(root: &Path, name: &str, body: &str) -> PathBuf {
        let (draft, program) = (root.join("draft"), root.join(name));
        fs::write(&draft, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&draft, fs::Permissions::from_mode(0o700)).unwrap();
        let copied = Command::new("cp").arg(&draft).arg(&program).status();
        assert!(copied.unwrap().success());
        program
    }

    /// Mounts below `mnt` take until `ROOT/go` is there; those whose first
    /// member is sdx fail then.
    fn slow(root: &Path) -> Places {
        let mut places = places(root);
        fs::create_dir(&places.mnt).unwrap();
        let mnt = places.mnt.display();
        fs::write(&places.mounts, format!("tdvolumes {mnt} tmpfs rw 0 0\n")).unwrap();
        let body = format!(
            "case $5 in */sda|*/sdx) while test -e {0}/mounts -a ! -e {0}/go; do sleep 0.05; done;; esac\n\
             case $5 in */sdx) echo 'bad superblock' >&2; exit 1;; esac\n\
             echo \"$5 $6 $2 rw,relatime,$4 0 0\" >> {0}/mounts",
            root.display()
        );
        places.mount = program(root, "mount", &body);
        places
    }

    /// The lock is taken until every mount has ended.
    fn free(places: &Places) -> Locked {
        let until = soon();
        loop {
            match lock(places) {
                Ok(locked) => return locked,
                Err(error) => assert!(Instant::now() < until, "{error}"),
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_slow_add_is_saved_and_goes_on_after_the_answer() {
        let dir = td_fs::TempDir::new("td-disks-slow").unwrap();
        let places = slow(dir.path());
        let add = Change::decode(&format!("add backup {UUID} btrfs data")).unwrap();
        let array = [backup(Kind::Btrfs, "/dev/sda")];
        let short = Instant::now() + Duration::from_millis(500);
        apply_found(&places, &add, &array, &[], short).unwrap();
        let row = format!("td-volumes-v1\nbackup {UUID} btrfs data\n");
        assert_eq!(saved(&places).unwrap(), row);
        let told = status(&places).unwrap();
        assert!(still_mounting(&told, "backup"), "{told}");
        assert!(!still_mounting(&told, "other"));
        // The mount holds the lock, so nothing is started beside it.
        let last = published(&places);
        for change in [
            add.clone(),
            Change::decode("remove backup").unwrap(),
            Change::decode(&format!("add other {UUID} btrfs data")).unwrap(),
        ] {
            let busy = apply_found(&places, &change, &array, &[], soon()).unwrap_err();
            assert!(busy.contains("busy"), "{busy}");
        }
        assert_eq!(saved(&places).unwrap(), row);
        assert_eq!(published(&places), last);
        fs::write(dir.path().join("go"), "").unwrap();
        drop(free(&places));
        // Nobody published this.
        let told = status(&places).unwrap();
        assert!(told.contains("/mnt/backup: mounted\n"), "{told}");
        // Asking again changes nothing.
        apply_found(&places, &add, &array, &[], soon()).unwrap();
        assert_eq!(saved(&places).unwrap(), row);
    }

    /// What a td-disks leaves that is ended while its mount runs.
    #[test]
    fn the_same_add_again_saves_what_a_stopped_one_mounted() {
        let dir = td_fs::TempDir::new("td-disks-stopped").unwrap();
        let places = slow(dir.path());
        let add = Change::decode(&format!("add backup {UUID} btrfs data")).unwrap();
        let array = [backup(Kind::Btrfs, "/dev/sda")];
        let mut child = {
            let locked = lock(&places).unwrap();
            let table = read_table(&places, &locked).unwrap().changed(&add).unwrap();
            let mounts = crate::mounts(&places.mounts, Vec::new()).unwrap();
            let row = table.get("backup").unwrap();
            let args = mountable(&places, row, &array, &mounts).unwrap().unwrap();
            let child = start(&places.mount, &args, &locked).unwrap();
            locked.lock.hand_off();
            child
        };
        assert!(apply_found(&places, &add, &array, &[], soon()).is_err());
        assert_eq!(saved(&places), None);
        fs::write(dir.path().join("go"), "").unwrap();
        assert!(child.wait().unwrap().success());
        drop(free(&places));
        // What is mounted there is not what any of these ask for.
        let other = Uuid([5; 16]);
        let beside = Found {
            uuid: other,
            ..backup(Kind::Btrfs, "/dev/sdb")
        };
        let ext4 = backup(Kind::Ext4, "/dev/sda");
        let half = Found {
            member: Some((1, 2)),
            ..backup(Kind::Btrfs, "/dev/sda")
        };
        let both = [array[0].clone(), beside];
        for (words, found, why) in [
            (
                format!("backup {other} btrfs data"),
                &both[..],
                "another filesystem",
            ),
            (format!("backup {other} btrfs data"), &array, "absent"),
            (format!("backup {UUID} ext4 data"), &array, "not as ext4"),
            (
                format!("backup {UUID} ext4 data"),
                std::slice::from_ref(&ext4),
                "another filesystem",
            ),
            (format!("backup {UUID} btrfs exec"), &array, "another mode"),
            (
                format!("backup {UUID} btrfs data"),
                std::slice::from_ref(&half),
                "incomplete",
            ),
            (
                format!("new {UUID} btrfs data"),
                &array,
                "already mounted at /",
            ),
        ] {
            let change = Change::decode(&format!("add {words}")).unwrap();
            let last = published(&places);
            let error = apply_found(&places, &change, found, &[], soon()).unwrap_err();
            assert!(error.contains(why), "{words}: {error}");
            let told = status(&places).unwrap();
            assert_eq!(refusal(&told, change.name()), Some(error.as_str()));
            assert_ne!(published(&places), last);
            assert_eq!(saved(&places), None, "{words}");
        }
        apply_found(&places, &add, &array, &[], soon()).unwrap();
        assert!(saved(&places).unwrap().contains(UUID));
        assert!(status(&places).unwrap().contains("/mnt/backup: mounted\n"));
        let once = fs::read_to_string(&places.mounts).unwrap();
        assert_eq!(once.matches("/mnt/backup ").count(), 1, "{once}");
    }

    #[test]
    fn a_repeated_add_mounts_a_saved_volume_and_keeps_it_when_that_fails() {
        let dir = td_fs::TempDir::new("td-disks-again").unwrap();
        let places = slow(dir.path());
        fs::write(dir.path().join("go"), "").unwrap();
        let row = format!("td-volumes-v1\nbackup {UUID} btrfs data\n");
        let table = Table::parse(&row).unwrap();
        write_table(&places, &lock(&places).unwrap(), &table).unwrap();
        let add = Change::decode(&format!("add backup {UUID} btrfs data")).unwrap();
        let bad = [backup(Kind::Btrfs, "/dev/sdx")];
        let error = apply_found(&places, &add, &bad, &[], soon()).unwrap_err();
        assert_eq!(error, "backup was not mounted: bad superblock");
        assert_eq!(saved(&places).unwrap(), row);
        let told = status(&places).unwrap();
        assert!(
            told.contains("/mnt/backup: not mounted: bad superblock\n"),
            "{told}"
        );
        assert_eq!(refusal(&told, "backup"), Some(error.as_str()));
        let other = Change::decode(&format!("add backup {UUID} btrfs exec")).unwrap();
        let array = [backup(Kind::Btrfs, "/dev/sda")];
        assert!(apply_found(&places, &other, &array, &[], soon()).is_err());
        // Neither of these writes the table that is right already.
        let file = || fs::metadata(places.state.join("table")).unwrap().ino();
        let before = file();
        for _ in 0..2 {
            apply_found(&places, &add, &array, &[], soon()).unwrap();
            let told = status(&places).unwrap();
            assert!(told.contains("/mnt/backup: mounted\n"), "{told}");
            assert_eq!(refusal(&told, "backup"), None);
        }
        assert_eq!(file(), before);
        assert_eq!(saved(&places).unwrap(), row);
        // An unmount that a stopped remove began is told too.
        fs::write(&places.mounts, "").unwrap();
        let told = status(&places).unwrap();
        assert!(told.contains("/mnt/backup: not mounted\n"), "{told}");
    }

    #[test]
    fn a_reason_that_ends_like_a_state_is_none() {
        let head = "  backup 1 btrfs data -> /mnt/backup";
        for (state, name) in [
            (MOUNTING, true),
            ("not mounted: odd: mounting", false),
            ("not mounting", false),
        ] {
            let line = format!("{head}: {state}");
            assert_eq!(row_state(&line), Some(("backup", state)));
            assert_eq!(still_mounting(&line, "backup"), name, "{state}");
        }
        assert_eq!(row_state("  /dev/sda btrfs 1 device 1 of 1"), None);
        assert_eq!(row_state("note: backup was not added: absent"), None);

        let dir = td_fs::TempDir::new("td-disks-reason").unwrap();
        let places = places(dir.path());
        fs::create_dir(&places.run).unwrap();
        let mnt = places.mnt.join("backup");
        let there = format!("/dev/sda {} btrfs rw 0 0\n", mnt.display());
        for (state, mounted, gone) in [
            ("mounting", "mounted", "mounting"),
            ("mounted", "mounted", "not mounted"),
            (
                "mounted, but not as asked: x",
                "mounted, but not as asked: x",
                "not mounted",
            ),
            (
                "not mounted: odd: mounted",
                "not mounted: odd: mounted",
                "not mounted: odd: mounted",
            ),
        ] {
            fs::write(status_file(&places), format!("{head}: {state}\n")).unwrap();
            for (mounts, want) in [(there.as_str(), mounted), ("", gone)] {
                fs::write(&places.mounts, mounts).unwrap();
                assert_eq!(status(&places).unwrap(), format!("{head}: {want}\n"));
            }
        }
    }

    /// When `apply` decides, and what the mount, the unmount and the save
    /// then do.
    #[derive(Clone, Copy, Debug, PartialEq)]
    enum When {
        InTime,
        Late,
        Fails,
        Slow,
        Unsaved,
        SlowUnsaved,
        Busy,
    }

    /// What a change leaves: whether `backup` is mounted and saved, how its
    /// row reads, and the reason of a refusal.
    type Left = (bool, bool, Option<&'static str>, Option<&'static str>);

    /// DESIGN.md's table, "Changing the table".
    #[test]
    fn every_change_does_what_the_table_says() {
        use When::{Fails, InTime, Late, Slow, Unsaved};
        const LATE: Option<&str> = Some("too long");
        const SAVE: Option<&str> = Some("save the volume table");
        const BAD: Option<&str> = Some("it failed");
        const ABSENT: Option<&str> = Some("not mounted: absent");
        const UP: Option<&str> = Some("mounted");
        const DOWN: Option<&str> = Some("not mounted");
        const WAITS: Option<&str> = Some("mounting");
        const TAKEN: Option<&str> = Some("already named");
        const ELSE: Option<&str> = Some("already mounted at /elsewhere");
        const NONE: Option<&str> = Some("no volume is named");
        let add = format!("add backup {UUID} btrfs data");
        let taken = format!("add backup {} btrfs data", Uuid([5; 16]));
        // The change, whether the volume is mounted at its place and saved
        // before, whether it is mounted elsewhere, and what is left.
        type Case<'a> = (&'a str, bool, bool, bool, [(When, Left); 5]);
        let cases: &[Case] = &[
            (
                &add,
                false,
                false,
                false,
                [
                    (InTime, (true, true, UP, None)),
                    (Late, (false, false, None, LATE)),
                    (Fails, (false, false, None, BAD)),
                    (Slow, (false, true, WAITS, None)),
                    (Unsaved, (false, false, None, SAVE)),
                ],
            ),
            // As a stopped add leaves it.
            (
                &add,
                true,
                false,
                false,
                [
                    (InTime, (true, true, UP, None)),
                    (Late, (true, false, None, LATE)),
                    (Fails, (true, true, UP, None)),
                    (Slow, (true, true, UP, None)),
                    (Unsaved, (true, false, None, SAVE)),
                ],
            ),
            (
                &add,
                false,
                true,
                false,
                [
                    (InTime, (true, true, UP, None)),
                    (Late, (false, true, ABSENT, LATE)),
                    (Fails, (false, true, Some("not mounted: it failed"), BAD)),
                    (Slow, (false, true, WAITS, None)),
                    (Unsaved, (true, true, UP, None)),
                ],
            ),
            (
                &add,
                true,
                true,
                false,
                [
                    (InTime, (true, true, UP, None)),
                    (Late, (true, true, UP, LATE)),
                    (Fails, (true, true, UP, None)),
                    (Slow, (true, true, UP, None)),
                    (Unsaved, (true, true, UP, None)),
                ],
            ),
            (
                &taken,
                true,
                true,
                false,
                [
                    (InTime, (true, true, UP, TAKEN)),
                    (Late, (true, true, UP, LATE)),
                    (Fails, (true, true, UP, TAKEN)),
                    (Slow, (true, true, UP, TAKEN)),
                    (Unsaved, (true, true, UP, TAKEN)),
                ],
            ),
            (
                &taken,
                false,
                true,
                false,
                [
                    (InTime, (false, true, ABSENT, TAKEN)),
                    (Late, (false, true, ABSENT, LATE)),
                    (Fails, (false, true, ABSENT, TAKEN)),
                    (Slow, (false, true, ABSENT, TAKEN)),
                    (Unsaved, (false, true, ABSENT, TAKEN)),
                ],
            ),
            (
                &add,
                false,
                false,
                true,
                [
                    (InTime, (false, false, None, ELSE)),
                    (Late, (false, false, None, LATE)),
                    (Fails, (false, false, None, ELSE)),
                    (Slow, (false, false, None, ELSE)),
                    (Unsaved, (false, false, None, ELSE)),
                ],
            ),
            (
                "remove backup",
                true,
                true,
                false,
                [
                    (InTime, (false, false, None, None)),
                    (Late, (true, true, UP, LATE)),
                    (Fails, (true, true, UP, Some("it stays mounted: it failed"))),
                    (Slow, (true, false, None, None)),
                    (Unsaved, (false, true, DOWN, SAVE)),
                ],
            ),
            (
                "remove backup",
                false,
                true,
                false,
                [
                    (InTime, (false, false, None, None)),
                    (Late, (false, true, ABSENT, LATE)),
                    (Fails, (false, false, None, None)),
                    (Slow, (false, false, None, None)),
                    (Unsaved, (false, true, ABSENT, SAVE)),
                ],
            ),
            (
                "remove backup",
                false,
                false,
                false,
                [
                    (InTime, (false, false, None, NONE)),
                    (Late, (false, false, None, LATE)),
                    (Fails, (false, false, None, NONE)),
                    (Slow, (false, false, None, NONE)),
                    (Unsaved, (false, false, None, NONE)),
                ],
            ),
        ];
        for (words, mounted, saved, elsewhere, left) in cases {
            for (when, left) in left {
                case(words, (*mounted, *saved, *elsewhere), *when, *left);
            }
            let row = saved.then_some(if *mounted {
                "mounted"
            } else {
                "not mounted: absent"
            });
            let left = (*mounted, *saved, row, Some("busy"));
            case(words, (*mounted, *saved, *elsewhere), When::Busy, left);
        }
        let left = (false, false, None, SAVE);
        case(&add, (false, false, false), When::SlowUnsaved, left);
    }

    fn case(words: &str, (up, kept, elsewhere): (bool, bool, bool), when: When, left: Left) {
        let what = format!("{words}, mounted {up}, saved {kept}, elsewhere {elsewhere}, {when:?}");
        let dir = td_fs::TempDir::new("td-disks-case").unwrap();
        let root = dir.path().display();
        let mut places = places(dir.path());
        let at = places.mnt.join("backup");
        fs::create_dir_all(places.mnt.join("other")).unwrap();
        let mnt = places.mnt.display();
        let base = format!("tdvolumes {mnt} tmpfs rw 0 0\n/dev/sdb {mnt}/other btrfs rw 0 0\n");
        fs::write(dir.path().join("base"), &base).unwrap();
        let mut mounts = base;
        if up {
            fs::create_dir(&at).unwrap();
            mounts.push_str(&format!(
                "/dev/sda {mnt}/backup btrfs rw,nosuid,nodev,noexec 0 0\n"
            ));
        }
        if elsewhere {
            mounts.push_str("/dev/sda /elsewhere btrfs rw 0 0\n");
        }
        fs::write(&places.mounts, mounts).unwrap();
        let how = match when {
            When::Fails => "echo 'it failed' >&2; exit 1".into(),
            When::Slow | When::SlowUnsaved => {
                format!("while test -e {root}/mounts -a ! -e {root}/go; do sleep 0.05; done")
            }
            _ => String::from(":"),
        };
        let mount = format!(
            "echo ran >> {root}/ran\n{how}\necho \"$5 $6 $2 rw,relatime,$4 0 0\" >> {root}/mounts"
        );
        places.mount = program(dir.path(), "mount", &mount);
        let umount = format!("echo ran >> {root}/ran\n{how}\ncat {root}/base > {root}/mounts");
        places.umount = program(dir.path(), "umount", &umount);

        let mut text = String::from("td-volumes-v1\n");
        for (n, name) in [(2, "other"), (3, "gone")] {
            text.push_str(&format!("{name} {} btrfs data\n", Uuid([n; 16])));
        }
        let row = format!("backup {UUID} btrfs data\n");
        if kept {
            text.push_str(&row);
        }
        let table = Table::parse(&text).unwrap();
        let file = places.state.join("table");
        let locked = lock(&places).unwrap();
        let absent = || String::from("not mounted: absent");
        let last = if up { "mounted".into() } else { absent() };
        let lines = ["mounted".into(), absent(), last];
        publish(&places, &table, &[], &lines, &[]);
        write_table(&places, &locked, &table).unwrap();
        let unsaved = matches!(when, When::Unsaved | When::SlowUnsaved);
        if unsaved {
            // No file replaces a directory.
            fs::remove_file(&file).unwrap();
            fs::create_dir(&file).unwrap();
        }
        let before = published(&places);

        let change = Change::decode(words).unwrap();
        let found = [
            backup(Kind::Btrfs, "/dev/sda"),
            Found {
                uuid: Uuid([5; 16]),
                ..backup(Kind::Btrfs, "/dev/sde")
            },
        ];
        let until = match when {
            When::Late => Instant::now(),
            When::Slow | When::SlowUnsaved => Instant::now() + Duration::from_millis(300),
            _ => soon(),
        };
        let answer = if when == When::Busy {
            let answer = apply_found(&places, &change, &found, &[], until);
            drop(locked);
            answer
        } else {
            apply_to(&places, &change, (locked, &table), (&found, &[]), until)
        };

        let (is_up, is_kept, state, why) = left;
        let mounts = crate::mounts(&places.mounts, Vec::new()).unwrap();
        assert_eq!(mounted_at(&mounts, &at), is_up, "{what}");
        assert!(mounted_at(&mounts, &places.mnt.join("other")), "{what}");
        if !unsaved {
            let now = saved(&places).unwrap();
            assert_eq!(now.contains(&row), is_kept, "{what}");
            assert!(now.contains("other ") && now.contains("gone "), "{what}");
        }
        let told = status(&places).unwrap();
        let states: Vec<_> = told.lines().filter_map(row_state).collect();
        let mut rows = vec![("other", "mounted"), ("gone", "not mounted: absent")];
        rows.extend(state.map(|state| ("backup", state)));
        assert_eq!(states, rows, "{what}");
        match why {
            None => assert_eq!(answer, Ok(()), "{what}"),
            Some(why) => {
                let error = answer.unwrap_err();
                assert!(error.contains(why), "{what}: {error}");
                let note = (when != When::Busy).then_some(error.as_str());
                assert_eq!(refusal(&told, "backup"), note, "{what}");
            }
        }
        assert_eq!(published(&places) != before, when != When::Busy, "{what}");
        if matches!(when, When::Late | When::Busy) {
            assert!(!dir.path().join("ran").exists(), "{what}");
            assert_eq!(at.exists(), up, "{what}");
        }
        fs::write(dir.path().join("go"), "").unwrap();
        drop(free(&places));
        if when == When::Slow && state == Some("mounting") {
            let told = status(&places).unwrap();
            assert!(told.contains("/mnt/backup: mounted\n"), "{what}: {told}");
        }
        if when == When::SlowUnsaved {
            let mounts = crate::mounts(&places.mounts, Vec::new()).unwrap();
            assert!(mounted_at(&mounts, &at), "{what}: the mount goes on");
        }
    }

    #[test]
    fn a_slow_volume_holds_up_no_other_at_boot() {
        let dir = td_fs::TempDir::new("td-disks-boot").unwrap();
        let places = slow(dir.path());
        let uuids = [1u8, 2, 3].map(|byte| Uuid([byte; 16]));
        let mut text = String::from("td-volumes-v1\n");
        let mut found = Vec::new();
        for (uuid, name) in uuids.iter().zip(["sda", "sdb", "sdx"]) {
            text.push_str(&format!("{name} {uuid} btrfs data\n"));
            found.push(Found {
                uuid: *uuid,
                ..backup(Kind::Btrfs, &format!("/dev/{name}"))
            });
        }
        let table = Table::parse(&text).unwrap();
        let locked = lock(&places).unwrap();
        let short = Duration::from_secs(1);
        let slow = settle(&places, &table, &found, &[], locked, short).unwrap_err();
        assert!(slow.contains("still mount"), "{slow}");
        let told = status(&places).unwrap();
        assert!(still_mounting(&told, "sda"), "{told}");
        assert!(told.contains("/mnt/sdb: mounted\n"), "{told}");
        assert!(still_mounting(&told, "sdx"), "{told}");
        assert!(lock(&places).is_err(), "what still mounts holds it");
        fs::write(dir.path().join("go"), "").unwrap();
        let locked = free(&places);
        assert!(status(&places).unwrap().contains("/mnt/sda: mounted\n"));
        // The next start tells how the other one fails.
        assert!(settle(&places, &table, &found, &[], locked, BOOT).is_err());
        let told = status(&places).unwrap();
        assert!(
            told.contains("/mnt/sdx: not mounted: bad superblock\n"),
            "{told}"
        );
        assert!(!places.mnt.join("sdx").exists());
    }

    #[test]
    fn a_slow_remove_leaves_the_table_and_goes_on() {
        let dir = td_fs::TempDir::new("td-disks-slow-remove").unwrap();
        let mut places = slow(dir.path());
        let root = dir.path().display();
        let body = format!(
            "while test -e {root}/mounts -a ! -e {root}/go; do sleep 0.05; done; : > {root}/mounts"
        );
        places.umount = program(dir.path(), "umount", &body);
        let mnt = places.mnt.join("backup");
        fs::write(
            &places.mounts,
            format!("/dev/sda {} btrfs rw 0 0\n", mnt.display()),
        )
        .unwrap();
        let table = Table::parse(&format!("td-volumes-v1\nbackup {UUID} btrfs data\n")).unwrap();
        write_table(&places, &lock(&places).unwrap(), &table).unwrap();
        let remove = Change::decode("remove backup").unwrap();
        let short = Instant::now() + Duration::from_millis(500);
        apply_found(&places, &remove, &[], &[], short).unwrap();
        assert_eq!(saved(&places).unwrap(), "td-volumes-v1\n");
        assert!(lock(&places).is_err());
        fs::write(dir.path().join("go"), "").unwrap();
        drop(free(&places));
        assert_eq!(fs::read_to_string(&places.mounts).unwrap(), "");
    }

    #[test]
    fn a_busy_remove_keeps_its_row_and_an_idle_one_publishes_status() {
        let dir = td_fs::TempDir::new("td-disks-remove").unwrap();
        let places = places(dir.path());
        let table = Table::parse(&format!("td-volumes-v1\nbackup {UUID} btrfs data\n")).unwrap();
        {
            let locked = lock(&places).unwrap();
            write_table(&places, &locked, &table).unwrap();
        }
        let before = saved(&places);
        let remove = Change::decode("remove backup").unwrap();
        fs::write(
            &places.mounts,
            format!(
                "/dev/sda {} btrfs rw 0 0\n",
                places.mnt.join("backup").display()
            ),
        )
        .unwrap();
        let busy = apply_found(&places, &remove, &[], &[], soon()).unwrap_err();
        assert!(busy.contains("it stays mounted: "), "{busy}");
        assert_eq!(saved(&places), before);
        fs::write(&places.mounts, "/dev/nvme0n1p3 / btrfs rw 0 0\n").unwrap();
        apply_found(&places, &remove, &[], &[], soon()).unwrap();
        assert_eq!(saved(&places).unwrap(), "td-volumes-v1\n");
        let status = status(&places).unwrap();
        assert!(status.contains("volumes:\n  none\n"), "{status}");
        assert!(
            apply_found(&places, &remove, &[], &[], soon()).is_err(),
            "gone already"
        );
    }

    #[test]
    fn mount_table_is_read_unescaped_and_in_use_filesystems_found() {
        let dir = td_fs::TempDir::new("td-disks-mounts").unwrap();
        let places = places(dir.path());
        fs::write(
            &places.mounts,
            "/dev/nvme0n1p3 / btrfs rw 0 0\ntdvolumes /mnt\\040x tmpfs rw 0 0\n",
        )
        .unwrap();
        let table = crate::mounts(&places.mounts, Vec::new()).unwrap();
        assert!(mounted_at(&table, Path::new("/mnt x")));
        let root = Found {
            device: "/dev/nvme0n1p3".into(),
            uuid: Uuid([9; 16]),
            kind: Kind::Btrfs,
            member: Some((1, 1)),
        };
        let other = Found {
            device: "/dev/sda".into(),
            uuid: Uuid([1; 16]),
            ..root.clone()
        };
        let found = [root.clone(), other];
        assert!(in_use(&found, &table).eq([&root]));
    }
}
