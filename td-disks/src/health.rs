//! What each fixed disk says of its own health, and what the kernel has
//! counted against each device of a mounted Btrfs (DESIGN.md, "Disk
//! health").
//!
//! `health-serve` asks nothing of a disk itself: it starts one child for
//! each, so a disk that does not answer holds up that child alone.

use crate::probe;
use crate::raw::{admission, attribute, label, told, under};
use crate::setting::Uuid;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

pub const SERVE: &str = "health-serve";
pub const READ: &str = "health-read";
/// Before the name of a partition, or of a disk, that did not say what is on it.
const UNREAD: &str = "unread ";

/// A health log or a SMART sector.
pub const PAGE: usize = 512;
pub const SENSE: usize = 64;
/// How often a disk is asked, in seconds.
const ROUND: u64 = 60 * 60;
/// How long a disk may take before the report says that it does not answer.
/// The question goes on, and its answer counts whenever it comes.
const ANSWER: Duration = Duration::from_secs(10);
/// How long the kernel waits for a disk before it resets its link or its
/// controller, in seconds: its own time for NVMe, and enough to spin up.
pub const PATIENCE: u64 = 60;
/// How often the kernel's own counts are read and the report is made anew.
const TICK: u64 = 60;
/// A report this old is not being kept up.
const STALE: u64 = 5 * 60;
/// How often the service looks at the clock that runs on while the computer
/// is suspended; its own sleep does not.
const GLANCE: Duration = Duration::from_secs(5);
/// Enough for the service to publish after the computer woke up.
const GRACE: Duration = Duration::from_secs(GLANCE.as_secs() + 2);

/// The three things an ATA disk is asked. None changes anything on it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ata {
    /// CHECK POWER MODE, which does not wake a disk that sleeps.
    Power,
    /// SMART RETURN STATUS: the disk's own verdict.
    Status,
    /// SMART READ DATA: its counts.
    Data,
}

/// What came back of one of them.
pub struct Reply {
    pub sense: [u8; SENSE],
    /// How much of it the kernel wrote.
    pub sensed: usize,
    /// The sector of `Ata::Data`; `None` when the transfer did not succeed.
    pub data: Option<[u8; PAGE]>,
}

/// How a disk is asked; the tests answer in its place. An error of the kind
/// `TimedOut` is the kernel's patience running out, after which it resets
/// the disk.
pub trait Ask {
    fn nvme(&self) -> io::Result<[u8; PAGE]>;
    fn ata(&self, what: Ata) -> io::Result<Reply>;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum State {
    Healthy,
    Worn,
    Failing,
    Incomplete,
    Unknown,
}

impl State {
    pub fn words(self) -> &'static str {
        match self {
            Self::Healthy => "healthy",
            Self::Worn => "worn",
            Self::Failing => "failing",
            Self::Incomplete => "incomplete",
            Self::Unknown => "not known",
        }
    }

    /// Which of two reasons stands.
    fn rank(self) -> u8 {
        match self {
            Self::Healthy => 0,
            Self::Unknown => 1,
            Self::Worn => 2,
            Self::Failing => 3,
            Self::Incomplete => 4,
        }
    }

    /// The state that a child's line begins with.
    fn of(line: &str) -> Self {
        let word = line.split_once(':').map_or(line, |(word, _)| word);
        [Self::Healthy, Self::Worn, Self::Failing, Self::Incomplete]
            .into_iter()
            .find(|state| state.words() == word)
            .unwrap_or(Self::Unknown)
    }
}

/// A state and the reasons for it.
#[derive(Debug)]
struct Verdict {
    state: State,
    why: String,
    /// The kernel's patience ran out on a question.
    silent: bool,
    /// Not all that it can tell was asked or answered.
    partial: bool,
}

impl Verdict {
    fn new(state: State) -> Self {
        Self {
            state,
            why: String::new(),
            silent: false,
            partial: false,
        }
    }

    fn because(state: State, why: std::fmt::Arguments<'_>) -> Self {
        Self {
            state,
            why: told(why),
            silent: false,
            partial: false,
        }
    }

    fn note(&mut self, why: std::fmt::Arguments<'_>) {
        if !self.why.is_empty() {
            push(&mut self.why, format_args!("; "));
        }
        push(&mut self.why, why);
    }

    /// Another reason; the worse state stays.
    fn add(&mut self, state: State, why: std::fmt::Arguments<'_>) {
        if state.rank() > self.state.rank() {
            self.state = state;
        }
        self.note(why);
    }

    /// A part of its answer is missing, which may be the worse one.
    fn gap(&mut self, why: std::fmt::Arguments<'_>) {
        self.partial = true;
        self.note(why);
    }

    /// The kernel gave up on it. What it said before that stays.
    fn silence(&mut self) {
        self.silent = true;
        self.add(
            State::Unknown,
            format_args!(
                "it did not answer within a minute, and is not asked again \
                 before the next start"
            ),
        );
    }

    fn line(&self) -> String {
        if self.why.is_empty() {
            told(format_args!("{}", self.state.words()))
        } else {
            told(format_args!("{}: {}", self.state.words(), self.why))
        }
    }
}

/// Append; without memory for it the report only says less.
fn push(text: &mut String, more: std::fmt::Arguments<'_>) {
    let _ = td_alloc::write_fmt_in(&admission(), text, more);
}

/// `once` or `N times`.
fn counted(count: u128) -> String {
    match count {
        1 => told(format_args!("once")),
        _ => told(format_args!("{count} times")),
    }
}

/// The NVMe SMART / Health Information log (log page 2).
fn nvme(page: &[u8; PAGE]) -> Verdict {
    // A disk that runs has a temperature and hours.
    if page.iter().all(|byte| *byte == 0) {
        return Verdict::because(State::Unknown, format_args!("its health log is empty"));
    }
    let byte = |at: usize| page.get(at).copied().unwrap_or_default();
    let warning = byte(0);
    let used = byte(5);
    let lost = page
        .get(160..176)
        .and_then(|bytes| bytes.try_into().ok())
        .map_or(0, u128::from_le_bytes);
    let mut verdict = Verdict::new(State::Healthy);
    for (bit, why) in [
        (0, "its spare room is nearly used up"),
        (2, "it says that it is no longer reliable"),
        (3, "it can only be read now"),
        (4, "its protection against a power cut failed"),
        (5, "its persistent memory is no longer reliable"),
    ] {
        if warning & 1 << bit != 0 {
            verdict.add(State::Failing, format_args!("{why}"));
        }
    }
    if lost > 0 {
        verdict.add(
            State::Failing,
            format_args!("it could not give back what was stored, {}", counted(lost)),
        );
    }
    let state = if used >= 100 {
        State::Worn
    } else {
        State::Healthy
    };
    // 255 stands for that and all above it.
    let more = if used == u8::MAX { " or more" } else { "" };
    verdict.add(state, format_args!("{used}%{more} of its rated life used"));
    if warning & 1 << 1 != 0 {
        verdict.note(format_args!("it is too hot or too cold now"));
    }
    verdict
}

/// The registers an ATA command left.
#[derive(Debug, Eq, PartialEq)]
struct Registers {
    refused: bool,
    count: u8,
    middle: u8,
    high: u8,
}

/// From the sense data of a command that asked for them, as a descriptor or
/// in the fixed format some adapters use (SAT-4, 12.2.2.7 and 12.2.2.8).
fn registers(reply: &Reply) -> Option<Registers> {
    let sense = reply.sense.get(..reply.sensed)?;
    let byte = |at: usize| sense.get(at).copied().unwrap_or_default();
    // A sense too short for the registers would read as zeros.
    let holds = |last: usize| sense.len() > last && usize::from(byte(7)) + 7 >= last;
    let [status, count, middle, high] = match byte(0) & 0x7f {
        0x72 | 0x73 => {
            // The ATA descriptor is the first where there are several.
            if (byte(8), byte(9)) != (0x09, 0x0c) || !holds(21) {
                return None;
            }
            [byte(21), byte(13), byte(17), byte(19)]
        }
        // "ATA pass through information available", or a refusal of it.
        0x70 | 0x71 if (byte(12), byte(13)) == (0, 0x1d) && holds(13) => {
            [byte(4), byte(6), byte(10), byte(11)]
        }
        _ => return None,
    };
    Some(Registers {
        // ERR, or DF: the disk could not do it.
        refused: status & 0x21 != 0,
        count,
        middle,
        high,
    })
}

/// A vendor attribute's raw value in a SMART data sector.
fn raw(data: &[u8; PAGE], id: u8) -> Option<u64> {
    let (entries, _) = data.get(2..362)?.as_chunks::<12>();
    let entry = entries.iter().find(|entry| entry.first() == Some(&id))?;
    let mut value = [0; 8];
    value.get_mut(..6)?.copy_from_slice(entry.get(5..11)?);
    Some(u64::from_le_bytes(value))
}

/// What the counts of a SMART data sector add. The numbers are the vendors'
/// own, but these four mean the same with all who have them.
fn attributes(verdict: &mut Verdict, data: &[u8; PAGE]) {
    if data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte)) != 0 {
        verdict.gap(format_args!("its counts are damaged and were left out"));
        return;
    }
    // The sum of nothing but zeros is right as well. A table that has
    // counts, but not one of these, is the disk's whole answer.
    let (entries, _) = data.get(2..362).unwrap_or_default().as_chunks::<12>();
    if entries.iter().all(|entry| entry.first() == Some(&0)) {
        verdict.gap(format_args!("its table of counts is empty"));
        return;
    }
    let count = |id| raw(data, id).unwrap_or_default();
    for (id, why) in [
        (197, "places that it cannot read"),
        (198, "places that it could not read in its own test"),
        (187, "reads or writes that it could not do"),
    ] {
        let count = count(id);
        if count > 0 {
            verdict.add(State::Failing, format_args!("{count} {why}"));
        }
    }
    // Some put other counts into the upper words.
    let replaced = count(5) & 0xffff;
    if replaced > 0 {
        verdict.add(
            State::Worn,
            format_args!("{replaced} bad places replaced by spare ones"),
        );
    }
}

/// An ATA disk's verdict, or `None` while it sleeps.
fn ata(ask: &impl Ask) -> io::Result<Option<Verdict>> {
    // A disk that does not know the question is awake.
    let power = registers(&ask.ata(Ata::Power)?).filter(|r| !r.refused);
    if power.is_some_and(|power| matches!(power.count, 0x00 | 0x01)) {
        return Ok(None);
    }
    let status = registers(&ask.ata(Ata::Status)?);
    let mut verdict = match status {
        Some(Registers { refused: true, .. }) => {
            return Ok(Some(Verdict::because(
                State::Unknown,
                format_args!("it has no SMART, or SMART is switched off"),
            )))
        }
        Some(Registers {
            middle: 0x4f,
            high: 0xc2,
            ..
        }) => Verdict::new(State::Healthy),
        Some(Registers {
            middle: 0xf4,
            high: 0x2c,
            ..
        }) => Verdict::because(
            State::Failing,
            format_args!("it says itself that it is about to fail"),
        ),
        _ => {
            // That verdict may be the worst that there is to tell.
            let mut verdict = Verdict::new(State::Unknown);
            verdict.gap(format_args!(
                "its adapter does not pass on the disk's own verdict"
            ));
            verdict
        }
    };
    match ask.ata(Ata::Data) {
        Ok(Reply {
            data: Some(data), ..
        }) => attributes(&mut verdict, &data),
        Err(error) if error.kind() == io::ErrorKind::TimedOut => verdict.silence(),
        _ => verdict.gap(format_args!("its counts could not be read")),
    }
    Ok(Some(verdict))
}

/// Where both halves read and write; the tests point them at a tree.
pub struct Places {
    pub sys: PathBuf,
    pub dev: PathBuf,
    pub btrfs: PathBuf,
    pub mounts: PathBuf,
    pub uptime: PathBuf,
    pub run: PathBuf,
    /// What asks one disk, as `PROGRAM health-read NAME DISKSEQ`.
    pub program: PathBuf,
    /// How long a reader waits for a newer report than an old one.
    pub grace: Duration,
    pub owner: u32,
}

impl Places {
    pub fn system() -> Self {
        Self {
            sys: "/sys/class/block".into(),
            dev: "/dev".into(),
            btrfs: "/sys/fs/btrfs".into(),
            mounts: "/proc/self/mounts".into(),
            uptime: "/proc/uptime".into(),
            run: "/run/td-disks".into(),
            program: "/bin/td-disks".into(),
            grace: GRACE,
            owner: 0,
        }
    }

    /// Seconds since the start, those asleep included.
    fn now(&self) -> Result<u64, String> {
        attribute(&self.uptime)
            .and_then(|text| text.split_once('.')?.0.parse().ok())
            .ok_or_else(|| told(format_args!("{} cannot be read", self.uptime.display())))
    }

    fn file(&self) -> PathBuf {
        under(&self.run, "health")
    }
}

/// The verdict of the disk with this sequence number, or that it sleeps.
fn verdict<A: Ask>(
    places: &Places,
    (name, sequence): (&str, &str),
    ask: impl FnOnce(File) -> A,
) -> Result<Option<Verdict>, String> {
    let entry = under(&places.sys, name);
    let unknown = |why: std::fmt::Arguments<'_>| Ok(Some(Verdict::because(State::Unknown, why)));
    if name.starts_with("vd") {
        return unknown(format_args!("a virtual disk keeps no health record"));
    }
    let is_nvme = name.starts_with("nvme");
    let vendor = attribute(&under(&under(&entry, "device"), "vendor"));
    if !is_nvme && vendor.as_deref() != Some("ATA") {
        return unknown(format_args!("td asks only NVMe and SATA disks"));
    }
    let file = match probe::node(&entry, &under(&places.dev, name)) {
        Ok(file) => file,
        Err(error) => return unknown(format_args!("it does not open: {error}")),
    };
    question(&entry, (name, sequence), || ask(file))
}

/// Ask an open disk. What is open stays the same disk, so once it is the
/// expected one, no other is ever asked.
fn question<A: Ask>(
    entry: &Path,
    (name, sequence): (&str, &str),
    ask: impl FnOnce() -> A,
) -> Result<Option<Verdict>, String> {
    same(entry, name, sequence)?;
    let ask = ask();
    let answer = if name.starts_with("nvme") {
        ask.nvme().map(|page| Some(nvme(&page)))
    } else {
        ata(&ask)
    };
    answer.or_else(|error| {
        if error.kind() != io::ErrorKind::TimedOut {
            let why = format_args!("it was asked, and that failed: {error}");
            return Ok(Some(Verdict::because(State::Unknown, why)));
        }
        let mut verdict = Verdict::new(State::Unknown);
        verdict.silence();
        Ok(Some(verdict))
    })
}

/// The name is still that of the disk with this sequence number.
fn same(entry: &Path, name: &str, sequence: &str) -> Result<(), String> {
    if attribute(&under(entry, "diskseq")).as_deref() != Some(sequence) {
        return Err(told(format_args!("{name} was exchanged")));
    }
    Ok(())
}

/// The child of `health-serve` for one disk. It writes the disk's line, or
/// `asleep`, then `silent` if the kernel gave up on it or `partial` if a part of
/// the answer is missing for another reason, and then one for each
/// member of a Btrfs that is on it, or `unread NAME` where that was not read.
pub fn read<A: Ask>(
    places: &Places,
    (name, sequence): (&str, &str),
    ask: impl FnOnce(File) -> A,
    out: &mut impl Write,
) -> Result<(), String> {
    if !probe::supported_name(name) {
        return Err(told(format_args!("{READ} DISK DISKSEQ")));
    }
    let entry = under(&places.sys, name);
    let answer = verdict(places, (name, sequence), ask)?;
    let mut text = String::new();
    match &answer {
        Some(verdict) => push(&mut text, format_args!("{}\n", verdict.line())),
        None => push(&mut text, format_args!("asleep\n")),
    }
    let silent = answer.as_ref().is_some_and(|verdict| verdict.silent);
    if answer.as_ref().is_some_and(|verdict| verdict.partial) && !silent {
        push(&mut text, format_args!("partial\n"));
    }
    if silent {
        push(&mut text, format_args!("silent\n"));
    }
    // Reading its superblocks could wake it, or hang as well.
    if answer.is_some() && !silent {
        let names = crate::raw::write::partitions(&entry, name);
        if names.is_err() {
            push(&mut text, format_args!("{UNREAD}{name}\n"));
        }
        let mut names = names.unwrap_or_default();
        if names.is_empty() {
            let whole = td_alloc::string_in(&admission(), name).unwrap_or_default();
            let _ = td_alloc::push_in(&admission(), &mut names, whole);
        }
        for name in &names {
            let device = probe::open(&under(&places.sys, name), &under(&places.dev, name), name);
            let found = device.and_then(|device| device.map_or(Ok(None), |d| probe::identify(&d)));
            match found {
                Ok(Some((uuid, _, Some((id, _))))) => {
                    push(&mut text, format_args!("{name} {uuid} {id}\n"));
                }
                Ok(_) => {}
                Err(_) => push(&mut text, format_args!("{UNREAD}{name}\n")),
            }
        }
    }
    same(&entry, name, sequence)?;
    out.write_all(text.as_bytes())
        .map_err(|e| told(format_args!("{e}")))
}

/// All of a report or of a child's answer, in the caller's storage; `None`
/// for one of more than a mebibyte, which neither comes near.
fn whole(mut from: impl Read, bytes: &mut Vec<u8>) -> Option<&str> {
    const MOST: usize = 1 << 20;
    bytes.clear();
    let mut part = [0; 4096];
    loop {
        match from.read(&mut part) {
            Ok(0) => return std::str::from_utf8(bytes).ok(),
            Ok(read) if bytes.len() + read > MOST => return None,
            Ok(read) => {
                let part = part.get(..read)?;
                td_alloc::extend_from_slice_in(&admission(), bytes, part).ok()?;
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return None,
        }
    }
}

/// A Btrfs member as its superblock names it.
struct Member {
    name: String,
    uuid: Uuid,
    device: u64,
}

fn member(line: &str) -> Option<Member> {
    let mut words = line.split(' ');
    let (name, uuid, device) = (words.next()?, words.next()?, words.next()?);
    Some(Member {
        name: td_alloc::string_in(&admission(), name).ok()?,
        uuid: Uuid::parse(uuid).ok()?,
        device: device.parse().ok()?,
    })
}

/// What a disk told, by its looks: an answer that says less than an earlier
/// one does not hide it.
#[derive(Debug, Default)]
struct Told {
    /// The last state that it gave, or a worse one from before that a partial
    /// answer since then could not take back.
    known: Option<(State, String)>,
    /// What came after that and gave no such state.
    since: Option<String>,
}

impl Told {
    /// Another answer, which is complete unless a part of it is missing.
    fn take(&mut self, line: &str, complete: bool) {
        let state = State::of(line);
        let gives = match &self.known {
            _ if state == State::Unknown => false,
            _ if complete => true,
            None | Some((State::Healthy, _)) => true,
            Some((known, before)) => state.rank() > known.rank() || before == line,
        };
        let line = told(format_args!("{line}"));
        if gives {
            self.known = Some((state, line));
            self.since = None;
        } else {
            self.since = Some(line);
        }
    }

    /// It sleeps, so whatever kept it from answering is over.
    fn sleep(&mut self) {
        self.since = None;
    }

    /// Its line with `since`, if there is that; `None` if it never answered.
    fn line(&self, since: Option<&str>) -> Option<String> {
        Some(match (&self.known, since) {
            (None, None) => return None,
            (None, Some(since)) => told(format_args!("{since}")),
            (Some((_, line)), None) => told(format_args!("{line}")),
            (Some((State::Healthy, line)), Some(since)) => {
                told(format_args!("{since}; its last answer was {line}"))
            }
            (Some((_, line)), Some(since)) => told(format_args!("{line}; now {since}")),
        })
    }
}

/// One fixed disk, by its name and the kernel's number for this very disk.
struct Disk {
    name: String,
    sequence: String,
    title: String,
    /// Its answers.
    told: Told,
    members: Vec<Member>,
    asleep: bool,
    /// The kernel gave up on it once, and it is not asked again.
    silent: bool,
    /// When it was last asked, in seconds since the start.
    asked: Option<u64>,
    /// Who asks it now, and since when by the service's own clock, which
    /// stands still while the computer is suspended.
    child: Option<(Child, Duration)>,
    here: bool,
}

/// The disk's name with what is printed on it.
fn title(entry: &Path, name: &str) -> String {
    let mut title = told(format_args!("{name}"));
    // A virtual disk has its serial number beside `device`.
    for (before, file) in [
        (" ", "device/model"),
        (" serial ", "device/serial"),
        (" serial ", "serial"),
    ] {
        let Some((bytes, used)) = label(&under(entry, file)).filter(|(_, used)| *used > 0) else {
            continue;
        };
        push(&mut title, format_args!("{before}"));
        for byte in bytes.iter().take(used) {
            let shown = match byte {
                b' '..=b'~' => char::from(*byte),
                _ => '_',
            };
            push(&mut title, format_args!("{shown}"));
        }
        if before == " serial " {
            break;
        }
    }
    title
}

impl Disk {
    fn line(&self, awake: Duration) -> String {
        let late = self
            .child
            .as_ref()
            .is_some_and(|(_, since)| awake.saturating_sub(*since) >= ANSWER);
        let unknown = State::Unknown.words();
        if late {
            let since = told(format_args!("{unknown}: it does not answer"));
            return self.told.line(Some(&since)).unwrap_or(since);
        }
        match (self.told.line(self.told.since.as_deref()), self.asleep) {
            (None, true) => told(format_args!(
                "{unknown}: it sleeps, and is not woken to be asked"
            )),
            (None, false) => told(format_args!("{unknown} yet: it is being asked")),
            (Some(line), true) => told(format_args!(
                "{line}; it sleeps now, so this is from before"
            )),
            (Some(line), false) => line,
        }
    }

    fn start(&mut self, program: &Path, now: u64, awake: Duration) {
        self.asked = Some(now);
        let child = Command::new(program)
            .args([READ, &self.name, &self.sequence])
            .env_clear()
            .current_dir("/")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn();
        match child {
            Ok(child) => self.child = Some((child, awake)),
            Err(error) => {
                let why = told(format_args!(
                    "{}: {}: {error}",
                    State::Unknown.words(),
                    program.display()
                ));
                self.asleep = false;
                self.told.take(&why, false);
            }
        }
    }

    /// Take the answer once the child ended. What it writes fits the pipe:
    /// a line for the disk and one for each partition.
    fn collect(&mut self) {
        let Some((child, _)) = &mut self.child else {
            return;
        };
        let Ok(Some(status)) = child.try_wait() else {
            return;
        };
        let mut bytes = Vec::new();
        let out = child.stdout.take();
        let text = out.and_then(|out| whole(out, &mut bytes));
        self.child = None;
        let mut lines = text.unwrap_or_default().lines().peekable();
        self.asleep = false;
        match lines.next().filter(|_| status.success()) {
            Some("asleep") => {
                self.asleep = true;
                self.told.sleep();
            }
            Some(line) => {
                // Each such question has the kernel reset the disk, which
                // holds up what else it does, so it gets no second one.
                self.silent = lines.next_if_eq(&"silent").is_some();
                let complete = !self.silent && lines.next_if_eq(&"partial").is_none();
                self.told.take(line, complete);
                // One that does not open or fell silent names no members,
                // nor does a partition that could not be read, and they are
                // still its.
                let unread = |member: &Member| {
                    let names = text.unwrap_or_default().lines();
                    names
                        .filter_map(|line| line.strip_prefix(UNREAD))
                        .any(|unread| unread == self.name || unread == member.name)
                };
                let mut kept = !complete || State::of(line) == State::Unknown;
                if !kept {
                    self.members.retain(unread);
                }
                for member in lines.filter_map(member) {
                    if std::mem::take(&mut kept) {
                        self.members.retain(unread);
                    }
                    let _ = td_alloc::push_in(&admission(), &mut self.members, member);
                }
            }
            None => self.told.take(
                &told(format_args!(
                    "{}: what asks it ended with an error",
                    State::Unknown.words()
                )),
                false,
            ),
        }
    }
}

/// Bring the list up to the disks that are there now. A disk that left
/// stays, unseen, until what asks it has ended.
fn look(places: &Places, disks: &mut Vec<Disk>) -> io::Result<()> {
    for disk in disks.iter_mut() {
        disk.here = false;
    }
    for name in probe::names(&places.sys)? {
        let entry = under(&places.sys, &name);
        let partition = under(&entry, "partition").exists();
        let empty = attribute(&under(&entry, "size")).is_none_or(|size| size == "0");
        if partition || empty || probe::on_usb(&entry).unwrap_or(true) {
            continue;
        }
        let Some(sequence) = attribute(&under(&entry, "diskseq")) else {
            continue;
        };
        let known = disks
            .iter_mut()
            .find(|disk| disk.name == name && disk.sequence == sequence);
        if let Some(disk) = known {
            disk.here = true;
            continue;
        }
        let disk = Disk {
            title: title(&entry, &name),
            name,
            sequence,
            told: Told::default(),
            members: Vec::new(),
            asleep: false,
            silent: false,
            asked: None,
            child: None,
            here: true,
        };
        td_alloc::push_in(&admission(), disks, disk).map_err(|_| io::ErrorKind::OutOfMemory)?;
    }
    disks.retain(|disk| disk.here || disk.child.is_some());
    disks.sort_unstable_by(|a, b| a.name.cmp(&b.name));
    Ok(())
}

/// The names in a directory, sorted; none when it cannot be read.
fn entries(dir: &Path) -> Vec<String> {
    let mut names = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let name = entry.file_name();
        let name = name
            .to_str()
            .and_then(|name| td_alloc::string_in(&admission(), name).ok());
        if let Some(name) = name {
            let _ = td_alloc::push_in(&admission(), &mut names, name);
        }
    }
    names.sort_unstable();
    names
}

/// The kernel's names for its five counts, and ours.
const COUNTS: &[(&str, &str)] = &[
    ("write_errs", "failed writes"),
    ("read_errs", "failed reads"),
    ("flush_errs", "failed flushes"),
    ("corruption_errs", "damaged blocks"),
    ("generation_errs", "outdated blocks"),
];

/// What a device has counted, empty for nothing; `None` unless all five are
/// there.
fn counts(text: &str) -> Option<String> {
    let mut told = String::new();
    for (key, words) in COUNTS {
        let count: u64 = text
            .lines()
            .find_map(|line| line.strip_prefix(key)?.strip_prefix(' '))?
            .parse()
            .ok()?;
        if count > 0 {
            let comma = if told.is_empty() { "" } else { ", " };
            push(&mut told, format_args!("{comma}{words}: {count}"));
        }
    }
    Some(told)
}

/// The name of a filesystem's device by the superblocks.
fn named<'a>(
    members: impl IntoIterator<Item = &'a Member>,
    uuid: Uuid,
    device: u64,
) -> Option<&'a str> {
    members
        .into_iter()
        .find(|member| member.uuid == uuid && member.device == device)
        .map(|member| member.name.as_str())
}

/// One mounted Btrfs, from what the kernel shows of it in sysfs. That opens
/// no disk, so none can hold it up.
fn filesystem<'a>(places: &Places, uuid: Uuid, member: impl Fn(u64) -> Option<&'a str>) -> Verdict {
    let root = under(&places.btrfs, &told(format_args!("{uuid}")));
    let names = entries(&under(&root, "devices"));
    let devices = under(&root, "devinfo");
    let mut ids: Vec<u64> = Vec::new();
    // Device 0 is the target of a replacement that runs.
    for id in entries(&devices).iter().filter_map(|id| id.parse().ok()) {
        if id != 0 {
            let _ = td_alloc::push_in(&admission(), &mut ids, id);
        }
    }
    ids.sort_unstable();
    if ids.is_empty() {
        return Verdict::because(State::Unknown, format_args!("the kernel names no device"));
    }
    let missing = |id: u64| {
        let info = under(&devices, &told(format_args!("{id}")));
        attribute(&under(&info, "missing")).as_deref() == Some("1")
    };
    let named = |id: u64| member(id).filter(|name| names.iter().any(|known| known == name));
    // The one device without a name has the one name that is left over. So
    // an encrypted disk is named, whose superblock is not on its partition.
    let mut nameless = ids
        .iter()
        .filter(|id| named(**id).is_none() && !missing(**id));
    let mut over = names
        .iter()
        .filter(|name| !ids.iter().any(|id| named(*id) == Some(name.as_str())));
    let rest = match (nameless.next(), nameless.next(), over.next(), over.next()) {
        (Some(id), None, Some(name), None) => Some((*id, name.as_str())),
        _ => None,
    };
    let mut verdict = Verdict::new(State::Healthy);
    for id in &ids {
        let info = under(&devices, &told(format_args!("{id}")));
        let name = named(*id).or_else(|| rest.filter(|(rest, _)| rest == id).map(|(_, name)| name));
        let shown = name.map_or_else(
            || told(format_args!("device {id}")),
            |name| told(format_args!("{name}")),
        );
        if missing(*id) {
            verdict.add(State::Incomplete, format_args!("device {id} is missing"));
        }
        let mut bytes = Vec::new();
        let stats = File::open(under(&info, "error_stats")).ok();
        match stats
            .and_then(|stats| whole(stats, &mut bytes))
            .and_then(counts)
        {
            Some(counted) if counted.is_empty() => {}
            Some(counted) => verdict.add(State::Failing, format_args!("{shown} has {counted}")),
            None if missing(*id) => {}
            None => verdict.add(
                State::Unknown,
                format_args!("the errors of {shown} could not be read"),
            ),
        }
    }
    if verdict.why.is_empty() {
        match ids.len() {
            1 => verdict.note(format_args!("no errors")),
            count => verdict.note(format_args!("no errors on its {count} devices")),
        }
    }
    verdict
}

/// Where a filesystem is mounted first, by the numbers of its devices: the
/// mount table may have another name for one than sysfs.
fn mounted(places: &Places, uuid: Uuid, mounts: &crate::table::Mounts) -> Option<String> {
    let root = under(&places.btrfs, &told(format_args!("{uuid}")));
    let names = entries(&under(&root, "devices"));
    let is_member = |source: &str| {
        let Ok(meta) = fs::metadata(source) else {
            return false;
        };
        names.iter().any(|name| {
            attribute(&under(&under(&places.sys, name), "dev"))
                .and_then(|text| probe::device_number(&text))
                .is_some_and(|number| probe::same(&meta, number))
        })
    };
    mounts
        .iter()
        .find(|(source, _)| source.starts_with('/') && is_member(source))
        .and_then(|(_, at)| td_alloc::string_in(&admission(), at).ok())
}

/// The report for `td-disks status`, without the time it was made.
fn report(places: &Places, disks: &[Disk], awake: Duration) -> String {
    let mut text = String::new();
    push(&mut text, format_args!("disk health:\n"));
    let mut none = true;
    for disk in disks.iter().filter(|disk| disk.here) {
        none = false;
        push(
            &mut text,
            format_args!("  {}: {}\n", disk.title, disk.line(awake)),
        );
    }
    if none {
        push(&mut text, format_args!("  no fixed disk\n"));
    }
    push(&mut text, format_args!("mounted Btrfs filesystems:\n"));
    let mounts = crate::mounts(&places.mounts, Vec::new());
    let mut none = true;
    for uuid in entries(&places.btrfs) {
        let Ok(uuid) = Uuid::parse(&uuid) else {
            continue;
        };
        none = false;
        let at = mounts
            .as_ref()
            .ok()
            .and_then(|mounts| mounted(places, uuid, mounts));
        let member = |id| named(disks.iter().flat_map(|disk| &disk.members), uuid, id);
        let line = filesystem(places, uuid, member).line();
        match at {
            Some(at) => push(&mut text, format_args!("  {uuid} at {}", at.escape_debug())),
            None => push(&mut text, format_args!("  {uuid}")),
        }
        push(&mut text, format_args!(": {line}\n"));
    }
    if none {
        push(&mut text, format_args!("  none\n"));
    }
    text
}

fn publish(places: &Places, text: &str, now: u64) -> Result<(), String> {
    crate::runtime::ensure_dir(&places.run, places.owner)?;
    td_fs::replace(
        &places.file(),
        told(format_args!("at {now}\n{text}")).as_bytes(),
        0o644,
    )
    .map_err(|e| told(format_args!("the disks' health was not published: {e}")))
}

/// What the service keeps between two looks.
#[derive(Default)]
pub struct Service {
    disks: Vec<Disk>,
    published: Option<(u64, String)>,
}

impl Service {
    /// Whether the report is not due again at `now`.
    fn fresh(&self, now: u64) -> bool {
        let at = self.published.as_ref().map(|(at, _)| *at);
        at.is_some_and(|at| now.saturating_sub(at) < TICK)
    }

    /// One look: take the answers that came, ask the disks whose hour is
    /// over and publish. `awake` is how long the service has run, without
    /// the time the computer was suspended. Says whether a disk still has to
    /// answer.
    pub fn step(&mut self, places: &Places, awake: Duration) -> Result<bool, String> {
        let now = places.now()?;
        look(places, &mut self.disks)
            .map_err(|e| told(format_args!("{}: {e}", places.sys.display())))?;
        for disk in &mut self.disks {
            disk.collect();
            let due = disk
                .asked
                .is_none_or(|asked| now.saturating_sub(asked) >= ROUND);
            if due && disk.here && !disk.silent && disk.child.is_none() {
                disk.start(&places.program, now, awake);
            }
        }
        let text = report(places, &self.disks, awake);
        let same = self.fresh(now)
            && self
                .published
                .as_ref()
                .is_some_and(|(_, before)| *before == text);
        if !same {
            publish(places, &text, now)?;
            self.published = Some((now, text));
        }
        Ok(self.disks.iter().any(|disk| disk.child.is_some()))
    }
}

/// The root service.
pub fn serve(places: &Places) -> Result<(), String> {
    let started = Instant::now();
    let mut service = Service::default();
    loop {
        if service.step(places, started.elapsed())? {
            std::thread::sleep(Duration::from_secs(1));
            continue;
        }
        while service.fresh(places.now()?) {
            std::thread::sleep(GLANCE);
        }
    }
}

/// The last report with the time it was made, in the caller's storage.
fn published<'a>(places: &Places, bytes: &'a mut Vec<u8>) -> Option<(u64, &'a str)> {
    let file = File::open(places.file()).ok()?;
    let (at, report) = whole(file, bytes)?.strip_prefix("at ")?.split_once('\n')?;
    Some((at.parse().ok()?, report))
}

/// The last report, for anyone, with its age when it is not kept up.
pub fn status(places: &Places, out: &mut impl Write) -> io::Result<()> {
    let mut bytes = Vec::new();
    let age = |at: u64| places.now().map_or(0, |now| now.saturating_sub(at));
    let mut report = published(places, &mut bytes);
    if report.is_some_and(|(at, _)| age(at) >= STALE) {
        // The computer may have woken up just now.
        std::thread::sleep(places.grace);
        report = published(places, &mut bytes);
    }
    let Some((at, report)) = report else {
        let why = if places.file().exists() {
            "its report cannot be read"
        } else {
            "the health service has not run"
        };
        return writeln!(out, "disk health:\n  not known: {why}");
    };
    out.write_all(report.as_bytes())?;
    let age = age(at);
    if age < STALE {
        return Ok(());
    }
    writeln!(
        out,
        "note: the health service does not run; this is from {} minutes ago",
        age / 60
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic, clippy::indexing_slicing)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    const RAID: &str = "6b1f0c52-83de-4c0a-9d5e-2f7a1c94e0b7";

    /// The service's own clock, which the tests move by hand.
    fn at(seconds: u64) -> Duration {
        Duration::from_secs(seconds)
    }

    fn told_status(places: &Places) -> String {
        let mut out = Vec::new();
        status(places, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    /// A log as a sound disk gives it: 40 °C, its spare room whole, 3% used.
    fn log() -> [u8; PAGE] {
        let mut page = [0; PAGE];
        page[1..6].copy_from_slice(&[0x39, 0x01, 100, 10, 3]);
        page[128] = 77;
        page
    }

    #[test]
    fn an_nvme_log_is_told_in_plain_words() {
        let told = |change: &dyn Fn(&mut [u8; PAGE])| {
            let mut page = log();
            change(&mut page);
            nvme(&page).line()
        };
        assert_eq!(told(&|_| {}), "healthy: 3% of its rated life used");
        assert_eq!(
            told(&|page| page[160] = 12),
            "failing: it could not give back what was stored, 12 times; \
             3% of its rated life used"
        );
        assert!(told(&|page| page[175] = 1).starts_with("failing"));
        assert!(told(&|page| page[160] = 1).contains("stored, once;"));
        assert_eq!(
            told(&|page| page[5] = 100),
            "worn: 100% of its rated life used"
        );
        assert_eq!(
            told(&|page| page[5] = 255),
            "worn: 255% or more of its rated life used"
        );
        for (bit, why) in [(0, "spare"), (2, "reliable"), (3, "read"), (4, "power")] {
            let line = told(&|page| page[0] = 1 << bit);
            assert!(
                line.starts_with("failing: ") && line.contains(why),
                "{line}"
            );
        }
        // Heat passes, so it is no failure.
        assert_eq!(
            told(&|page| page[0] = 2),
            "healthy: 3% of its rated life used; it is too hot or too cold now"
        );
        // A worn disk that also lost data is failing.
        let line = told(&|page| (page[5], page[160]) = (120, 1));
        assert!(line.starts_with("failing: ") && line.contains("120%"));
        assert_eq!(nvme(&[0; PAGE]).state, State::Unknown);
    }

    /// An ATA disk with these registers after its commands.
    struct Sata {
        power: u8,
        status: [u8; SENSE],
        data: Option<[u8; PAGE]>,
        asked: RefCell<Vec<Ata>>,
    }

    impl Ask for Sata {
        fn nvme(&self) -> io::Result<[u8; PAGE]> {
            panic!("an ATA disk was asked for an NVMe log")
        }
        fn ata(&self, what: Ata) -> io::Result<Reply> {
            self.asked.borrow_mut().push(what);
            let sense = match what {
                Ata::Power => described(0x50, self.power, 0, 0),
                Ata::Status => self.status,
                Ata::Data => [0; SENSE],
            };
            let data = self.data.filter(|_| what == Ata::Data);
            let sensed = SENSE;
            Ok(Reply {
                sense,
                sensed,
                data,
            })
        }
    }

    fn described(status: u8, count: u8, middle: u8, high: u8) -> [u8; SENSE] {
        let mut sense = [0; SENSE];
        sense[..10].copy_from_slice(&[0x72, 1, 0, 0x1d, 0, 0, 0, 14, 0x09, 0x0c]);
        (sense[13], sense[17], sense[19], sense[21]) = (count, middle, high, status);
        sense
    }

    fn smart(values: &[(u8, u64)]) -> [u8; PAGE] {
        let mut data = [0; PAGE];
        data[0] = 16;
        for (slot, (id, value)) in values.iter().enumerate() {
            let at = 2 + slot * 12;
            data[at] = *id;
            data[at + 5..at + 11].copy_from_slice(&value.to_le_bytes()[..6]);
        }
        let sum = data.iter().fold(0u8, |sum, byte| sum.wrapping_add(*byte));
        data[511] = sum.wrapping_neg();
        data
    }

    fn sata(status: [u8; SENSE], data: Option<[u8; PAGE]>) -> Sata {
        Sata {
            power: 0xff,
            status,
            data,
            asked: RefCell::default(),
        }
    }

    const SOUND: (u8, u8, u8, u8) = (0x50, 0, 0x4f, 0xc2);

    fn sound() -> [u8; SENSE] {
        described(SOUND.0, SOUND.1, SOUND.2, SOUND.3)
    }

    #[test]
    fn an_ata_disk_is_told_by_its_verdict_and_its_counts() {
        let line = |disk: Sata| ata(&disk).unwrap().unwrap().line();
        let counts = [(5, 0), (9, 31_000), (197, 0), (198, 0)];
        assert_eq!(line(sata(sound(), Some(smart(&counts)))), "healthy");
        assert_eq!(
            line(sata(described(0x50, 0, 0xf4, 0x2c), Some(smart(&counts)))),
            "failing: it says itself that it is about to fail"
        );
        assert_eq!(
            line(sata(sound(), Some(smart(&[(5, 3), (197, 8)])))),
            "failing: 8 places that it cannot read; 3 bad places replaced by spare ones"
        );
        // The upper words of attribute 5 are not the count.
        assert_eq!(
            line(sata(sound(), Some(smart(&[(5, 7 << 32 | 2)])))),
            "worn: 2 bad places replaced by spare ones"
        );
        let mut damaged = smart(&[(197, 8)]);
        damaged[400] ^= 1;
        assert_eq!(
            line(sata(sound(), Some(damaged))),
            "healthy: its counts are damaged and were left out"
        );
        assert_eq!(
            line(sata(sound(), None)),
            "healthy: its counts could not be read"
        );
        // Refused, and an adapter that gives no registers.
        assert!(line(sata(described(0x51, 0, 0, 0), None)).starts_with("not known: it has no"));
        let silent = line(sata([0; SENSE], Some(smart(&counts))));
        assert!(silent.starts_with("not known: its adapter"), "{silent}");
        let silent = line(sata([0; SENSE], Some(smart(&[(197, 1)]))));
        assert!(silent.starts_with("failing: "), "{silent}");
        // The same registers in the fixed format.
        let mut fixed = [0; SENSE];
        fixed[..14].copy_from_slice(&[0x70, 0, 1, 0, 0x50, 0, 0, 10, 0, 0, 0x4f, 0xc2, 0, 0x1d]);
        let reply = |sense: [u8; SENSE], sensed| {
            registers(&Reply {
                sense,
                sensed,
                data: None,
            })
        };
        let whole = reply(sound(), 22);
        assert!(whole.is_some());
        assert_eq!(reply(fixed, 18), whole);
        // One that was cut off is no answer: its zeros would say "asleep".
        assert_eq!(reply(sound(), 21), None);
        assert_eq!(reply(fixed, 13), None);
        let mut short = sound();
        short[7] = 12;
        assert_eq!(reply(short, SENSE), None);
    }

    #[test]
    fn a_sleeping_ata_disk_is_asked_nothing_that_wakes_it() {
        let mut disk = sata(sound(), None);
        disk.power = 0;
        assert!(ata(&disk).unwrap().is_none());
        assert_eq!(*disk.asked.borrow(), [Ata::Power]);
    }

    fn places(root: &Path) -> Places {
        for name in ["sys", "dev", "btrfs", "run"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        fs::set_permissions(root.join("run"), fs::Permissions::from_mode(0o755)).unwrap();
        fs::write(root.join("mounts"), "").unwrap();
        fs::write(root.join("uptime"), "100.00 50.00\n").unwrap();
        Places {
            sys: root.join("sys"),
            dev: root.join("dev"),
            btrfs: root.join("btrfs"),
            mounts: root.join("mounts"),
            uptime: root.join("uptime"),
            run: root.join("run"),
            program: root.join("asks"),
            grace: Duration::ZERO,
            owner: fs::metadata(root).unwrap().uid(),
        }
    }

    fn disk(places: &Places, name: &str, sequence: &str) {
        let entry = places.sys.join(name);
        fs::create_dir_all(entry.join("device")).unwrap();
        fs::write(entry.join("size"), "2048\n").unwrap();
        fs::write(entry.join("diskseq"), format!("{sequence}\n")).unwrap();
        fs::write(entry.join("device/model"), format!("Disk\u{7} {name}   \n")).unwrap();
        fs::write(entry.join("device/serial"), "S1\n").unwrap();
    }

    #[test]
    fn a_disk_is_named_by_its_serial_number_wherever_sysfs_has_it() {
        let dir = td_fs::TempDir::new("td-disks-title").unwrap();
        let places = places(dir.path());
        disk(&places, "vda", "1");
        let entry = places.sys.join("vda");
        assert_eq!(title(&entry, "vda"), "vda Disk_ vda serial S1");
        fs::write(entry.join("serial"), "V1").unwrap();
        assert_eq!(title(&entry, "vda"), "vda Disk_ vda serial S1");
        fs::remove_file(entry.join("device/serial")).unwrap();
        assert_eq!(title(&entry, "vda"), "vda Disk_ vda serial V1");
        fs::remove_file(entry.join("serial")).unwrap();
        assert_eq!(title(&entry, "vda"), "vda Disk_ vda");
    }

    /// A device of the filesystem: its errors, and whether it is missing.
    fn device(places: &Places, id: u64, missing: bool, errors: [u64; 5]) {
        let info = places.btrfs.join(RAID).join("devinfo").join(id.to_string());
        fs::create_dir_all(&info).unwrap();
        fs::write(info.join("missing"), format!("{}\n", u8::from(missing))).unwrap();
        let text: String = COUNTS
            .iter()
            .zip(errors)
            .map(|((key, _), count)| format!("{key} {count}\n"))
            .collect();
        fs::write(info.join("error_stats"), text).unwrap();
    }

    #[test]
    fn a_btrfs_names_the_device_that_is_missing_or_has_errors() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let places = places(dir.path());
        let uuid = Uuid::parse(RAID).unwrap();
        let members = [("sda", 1), ("sdb", 2)].map(|(name, device)| Member {
            name: name.into(),
            uuid,
            device,
        });
        let line = || filesystem(&places, uuid, |id| named(&members, uuid, id)).line();
        assert!(line().starts_with("not known: "));
        device(&places, 1, false, [0; 5]);
        device(&places, 2, false, [0; 5]);
        let devices = places.btrfs.join(RAID).join("devices");
        fs::create_dir(&devices).unwrap();
        for name in ["sda", "sdb"] {
            fs::create_dir(places.sys.join(name)).unwrap();
            symlink(places.sys.join(name), devices.join(name)).unwrap();
        }
        assert_eq!(line(), "healthy: no errors on its 2 devices");
        device(&places, 2, false, [0, 2, 0, 5, 0]);
        assert_eq!(
            line(),
            "failing: sdb has failed reads: 2, damaged blocks: 5"
        );
        // More and longer counts than any kernel has now.
        let stats = places.btrfs.join(RAID).join("devinfo/2/error_stats");
        let mut text = format!("other_errs {}\n", "9".repeat(100));
        text += &fs::read_to_string(&stats).unwrap();
        fs::write(
            &stats,
            text.replace("read_errs 2", &format!("read_errs {}", u64::MAX)),
        )
        .unwrap();
        assert!(line().contains("damaged blocks: 5"), "{}", line());
        // Mounted without it, or pulled out since.
        fs::remove_file(devices.join("sdb")).unwrap();
        device(&places, 2, true, [0; 5]);
        assert_eq!(line(), "incomplete: device 2 is missing");
        fs::write(
            places.btrfs.join(RAID).join("devinfo/1/error_stats"),
            "invalid\n",
        )
        .unwrap();
        assert_eq!(
            line(),
            "incomplete: the errors of sda could not be read; device 2 is missing"
        );
    }

    #[test]
    fn the_last_device_without_a_name_has_the_name_that_is_left() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let places = places(dir.path());
        let uuid = Uuid::parse(RAID).unwrap();
        device(&places, 1, false, [1, 0, 0, 0, 0]);
        fs::create_dir_all(places.btrfs.join(RAID).join("devices/dm-0")).unwrap();
        fs::create_dir(places.sys.join("dm-0")).unwrap();
        let line = || filesystem(&places, uuid, |_| None).line();
        assert_eq!(line(), "failing: dm-0 has failed writes: 1");
        // With two of each nobody knows which is which.
        device(&places, 2, false, [0; 5]);
        fs::create_dir(places.btrfs.join(RAID).join("devices/dm-1")).unwrap();
        fs::create_dir(places.sys.join("dm-1")).unwrap();
        assert_eq!(line(), "failing: device 1 has failed writes: 1");
    }

    /// `cp` writes it, so that no child of another test has it open for
    /// writing while it starts.
    fn program(places: &Places, body: &str) {
        let draft = places.run.join("draft");
        fs::write(&draft, format!("#!/bin/sh\n{body}\n")).unwrap();
        fs::set_permissions(&draft, fs::Permissions::from_mode(0o700)).unwrap();
        let copied = Command::new("cp").arg(&draft).arg(&places.program).status();
        assert!(copied.unwrap().success());
    }

    fn until(places: &Places, service: &mut Service, done: impl Fn(&str) -> bool) -> String {
        for _ in 0..600 {
            service.step(places, at(0)).unwrap();
            let text = told_status(places);
            if done(&text) {
                return text;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the report stays: {}", told_status(places));
    }

    #[test]
    fn a_disk_that_does_not_answer_holds_up_no_other() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let root = dir.path();
        let places = places(root);
        assert!(told_status(&places).contains("the health service has not run"));
        disk(&places, "nvme0n1", "1");
        disk(&places, "sda", "2");
        fs::create_dir(places.sys.join("sda1")).unwrap();
        fs::write(places.sys.join("sda1/partition"), "1\n").unwrap();
        let go = root.join("go");
        let starts = root.join("starts");
        program(
            &places,
            &format!(
                "echo \"$2 $3\" >> {starts}\n\
                 if [ \"$2\" = sda ]; then\n\
                 while [ ! -e {go} ] && [ -e {starts} ]; do /bin/sleep 0.05; done\n\
                 echo 'failing: lost'; echo 'sda {RAID} 2'; exit 0\n\
                 fi\n\
                 echo 'healthy: well'",
                starts = starts.display(),
                go = go.display()
            ),
        );
        let mut service = Service::default();
        let text = until(&places, &mut service, |text| text.contains("well"));
        assert!(
            text.contains("  nvme0n1 Disk_ nvme0n1 serial S1: healthy: well\n"),
            "{text}"
        );
        assert!(text.contains("  sda Disk_ sda serial S1: not known yet: it is being asked\n"));
        assert!(!text.contains("sda1"), "a partition is no disk");

        // The computer was suspended for an hour: that is no time in which
        // the disk could answer, and it is not asked twice.
        fs::write(root.join("uptime"), "3800.00 1.00\n").unwrap();
        assert!(service.step(&places, at(9)).unwrap());
        assert!(!told_status(&places).contains("does not answer"));
        assert!(service.step(&places, at(10)).unwrap());
        assert!(told_status(&places).contains("serial S1: not known: it does not answer\n"));
        until(&places, &mut service, |_| {
            fs::read_to_string(&starts).unwrap().lines().count() == 3
        });
        let started = fs::read_to_string(&starts).unwrap();
        assert_eq!(started.matches("sda 2").count(), 1, "{started}");

        // Its answer counts when it comes.
        fs::write(&go, "").unwrap();
        let text = until(&places, &mut service, |text| text.contains("lost"));
        assert!(text.contains("serial S1: failing: lost\n"), "{text}");
        let sda = service.disks.iter().find(|disk| disk.name == "sda");
        assert_eq!(sda.unwrap().members[0].device, 2);

        // A report that nobody keeps up says so.
        fs::write(root.join("uptime"), "7400.00 1.00\n").unwrap();
        assert!(told_status(&places).contains("does not run; this is from 60 minutes ago"));

        // A disk that left is no longer told of.
        fs::remove_dir_all(places.sys.join("sda")).unwrap();
        until(&places, &mut service, |text| !text.contains("sda"));
    }

    #[test]
    fn a_failed_or_sleeping_disk_keeps_what_is_known() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let places = places(dir.path());
        disk(&places, "sda", "2");
        let mut service = Service::default();
        program(&places, "echo asleep");
        until(&places, &mut service, |text| {
            text.contains("not known: it sleeps")
        });
        for (hour, body, told) in [
            (1, "echo 'worn: old'", "worn: old\n"),
            (
                2,
                "echo asleep",
                "worn: old; it sleeps now, so this is from before\n",
            ),
            (
                3,
                "echo 'healthy: half'; exit 1",
                "worn: old; now not known: what asks it ended with an error\n",
            ),
        ] {
            program(&places, body);
            fs::write(&places.uptime, format!("{}.00 1.00\n", 100 + hour * ROUND)).unwrap();
            until(&places, &mut service, |text| text.contains(told));
        }
    }

    /// Every earlier answer with every later one: a worse state is taken
    /// back only by a complete answer, and a silence never hides one.
    #[test]
    fn a_later_answer_that_says_less_hides_no_earlier_one() {
        let (sound, worn, bad) = ("healthy: 3%", "worn: old", "failing: lost");
        let (sick, half) = ("failing: says so", "healthy: no counts");
        let (error, mute) = ("not known: refused", "not known: silent");
        let asleep = "; it sleeps now, so this is from before";
        // A complete one replaces all; `sick` is one of a disk that then
        // fell silent, and `half` one without its counts.
        for (before, later, complete, line) in [
            (None, sound, true, "healthy: 3%"),
            (None, bad, true, "failing: lost"),
            (None, half, false, "healthy: no counts"),
            (None, sick, false, "failing: says so"),
            (None, error, true, "not known: refused"),
            (None, mute, false, "not known: silent"),
            (Some(sound), worn, true, "worn: old"),
            (Some(sound), half, false, "healthy: no counts"),
            (Some(sound), sick, false, "failing: says so"),
            (
                Some(sound),
                error,
                true,
                "not known: refused; its last answer was healthy: 3%",
            ),
            (
                Some(sound),
                mute,
                false,
                "not known: silent; its last answer was healthy: 3%",
            ),
            (Some(worn), sound, true, "healthy: 3%"),
            (Some(worn), bad, true, "failing: lost"),
            (Some(worn), half, false, "worn: old; now healthy: no counts"),
            (Some(worn), sick, false, "failing: says so"),
            (Some(worn), error, true, "worn: old; now not known: refused"),
            (Some(worn), mute, false, "worn: old; now not known: silent"),
            (Some(bad), sound, true, "healthy: 3%"),
            (Some(bad), worn, true, "worn: old"),
            (
                Some(bad),
                half,
                false,
                "failing: lost; now healthy: no counts",
            ),
            (
                Some(bad),
                sick,
                false,
                "failing: lost; now failing: says so",
            ),
            (
                Some(bad),
                error,
                true,
                "failing: lost; now not known: refused",
            ),
            (
                Some(bad),
                mute,
                false,
                "failing: lost; now not known: silent",
            ),
            (Some(sick), sick, false, "failing: says so"),
            (Some(error), sound, true, "healthy: 3%"),
            (Some(error), mute, false, "not known: silent"),
            (Some(mute), bad, true, "failing: lost"),
        ] {
            let mut disk = Disk {
                name: "sda".into(),
                sequence: "1".into(),
                title: "sda".into(),
                told: Told::default(),
                members: Vec::new(),
                asleep: false,
                silent: false,
                asked: None,
                child: None,
                here: true,
            };
            if let Some(before) = before {
                disk.told.take(before, true);
                // It slept in between, or was asked and took its time.
                disk.told.sleep();
            }
            disk.told.take(later, complete);
            assert_eq!(disk.line(at(0)), line, "{before:?} {later}");
            // Another failure to answer changes only what is so now.
            let state = State::of(line);
            disk.told.take("not known: again", false);
            let again = disk.line(at(0));
            if matches!(state, State::Worn | State::Failing) {
                assert_eq!(State::of(&again), state, "{again}");
            }
            assert!(again.contains("not known: again"), "{again}");
            // Asleep, it only loses what kept it from answering.
            disk.told.sleep();
            disk.child = Some((Command::new("true").spawn().unwrap(), at(0)));
            let late = disk.line(ANSWER);
            assert!(late.contains("not known: it does not answer"), "{late}");
            if matches!(state, State::Worn | State::Failing) {
                assert_eq!(State::of(&late), state, "{late}");
            }
            disk.child.take().unwrap().0.wait().unwrap();
            disk.asleep = true;
            let sleeping = disk.line(at(0));
            match &disk.told.known {
                Some((_, known)) => assert_eq!(sleeping, format!("{known}{asleep}")),
                None => assert!(sleeping.starts_with("not known: it sleeps"), "{sleeping}"),
            }
        }
    }

    /// Every answer that a disk can give after it was found failing: only
    /// one with the disk's own verdict and its counts takes that back.
    #[test]
    fn a_disk_that_leaves_out_a_part_stays_failing() {
        let counts = |found: &[(u8, u64)]| Some(smart(found));
        let mut damaged = smart(&[(5, 3)]);
        damaged[400] ^= 1;
        let failing = described(0x50, 0, 0xf4, 0x2c);
        let mut short = sound();
        short[7] = 12;
        for (status, own) in [
            (sound(), true),
            (failing, true),
            // No registers, half of them, some that mean nothing, a refusal.
            ([0; SENSE], false),
            (short, false),
            (described(0x50, 0, 1, 2), false),
            (described(0x51, 0, 0, 0), false),
        ] {
            for (data, intact) in [
                (counts(&[(5, 0), (197, 0)]), true),
                (counts(&[(9, 1)]), true),
                (counts(&[(5, 3)]), true),
                (counts(&[(197, 8)]), true),
                (None, false),
                (Some(damaged), false),
                (Some([0; PAGE]), false),
                (counts(&[]), false),
            ] {
                let verdict = ata(&sata(status, data)).unwrap().unwrap();
                let mut told = Told::default();
                told.take("failing: lost", true);
                told.take(&verdict.line(), !verdict.partial && !verdict.silent);
                let line = told.line(told.since.as_deref()).unwrap();
                let whole = own && intact;
                assert_eq!(!line.starts_with("failing: lost; now "), whole, "{line}");
                let mut first = Told::default();
                first.take(&verdict.line(), whole);
                assert_eq!(first.line(first.since.as_deref()), Some(verdict.line()));
            }
        }
        // An NVMe disk tells all in one page, or nothing.
        for (page, whole) in [(log(), true), ([0; PAGE], false)] {
            let verdict = nvme(&page);
            let mut told = Told::default();
            told.take("failing: lost", true);
            told.take(&verdict.line(), !verdict.partial);
            let line = told.line(told.since.as_deref()).unwrap();
            assert_eq!(!line.starts_with("failing: lost; now "), whole, "{line}");
        }
    }

    #[test]
    fn a_child_that_does_not_start_is_no_sleep_and_unread_members_stay() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let places = places(dir.path());
        disk(&places, "sda", "2");
        let mut service = Service::default();
        program(
            &places,
            &format!("printf 'healthy: fine\\nsda1 {RAID} 1\\nsda2 {RAID} 2\\n'"),
        );
        until(&places, &mut service, |text| text.contains("fine\n"));
        for (at, lines) in [
            ("4000", "healthy: half\\nunread sda2\\n"),
            // Neither is it forgotten when another is named again.
            (
                "8000",
                "healthy: part\\npartial\\nunread sda2\\nsda1 RAID 1\\n",
            ),
        ] {
            program(
                &places,
                &format!("printf '{}'", lines.replace("RAID", RAID)),
            );
            fs::write(&places.uptime, format!("{at}.00 1.00\n")).unwrap();
            let end = if at == "4000" { "half\n" } else { "part\n" };
            until(&places, &mut service, |text| text.contains(end));
            let members = service.disks[0].members.iter().map(|m| m.device);
            let left: Vec<_> = members.collect();
            let all: &[u64] = if at == "4000" { &[2] } else { &[2, 1] };
            assert_eq!(left, all);
        }
        program(&places, "echo asleep");
        fs::write(&places.uptime, "12000.00 1.00\n").unwrap();
        until(&places, &mut service, |text| text.contains("sleeps now"));
        fs::remove_file(&places.program).unwrap();
        fs::write(&places.uptime, "16000.00 1.00\n").unwrap();
        let text = until(&places, &mut service, |text| text.contains("No such file"));
        assert!(!text.contains("sleeps"), "{text}");
    }

    #[test]
    fn a_child_tells_why_a_disk_cannot_be_asked() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let places = places(dir.path());
        let told = |name: &str, sequence: &str| {
            let mut out = Vec::new();
            let disk = |_| sata(sound(), None);
            read(&places, (name, sequence), disk, &mut out)
                .map(|()| String::from_utf8(out).unwrap())
        };
        disk(&places, "vda", "1");
        assert!(told("vda", "1").unwrap().contains("virtual disk"));
        assert!(told("vda", "2").unwrap_err().contains("exchanged"));
        disk(&places, "sda", "2");
        assert!(told("sda", "2").unwrap().contains("only NVMe and SATA"));
        fs::write(places.sys.join("sda/device/vendor"), "ATA     \n").unwrap();
        assert!(told("sda", "2").unwrap().contains("it does not open"));
        // A file in the place of a disk is never asked.
        fs::write(places.sys.join("sda/dev"), "8:0\n").unwrap();
        fs::write(places.dev.join("sda"), "").unwrap();
        assert!(told("sda", "2").unwrap().contains("it does not open"));
        assert!(told("../sda", "2").is_err());
    }

    #[test]
    fn a_disk_that_the_kernel_gave_up_is_not_asked_again() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let root = dir.path();
        let places = places(root);
        disk(&places, "sda", "2");
        let starts = || {
            let text = fs::read_to_string(root.join("starts")).unwrap();
            text.lines().count()
        };
        let answer = |lines: &str| {
            let root = root.display();
            program(
                &places,
                &format!("echo start >> {root}/starts\nprintf '{lines}'"),
            );
        };
        let mut service = Service::default();
        answer(&format!("failing: lost\\nsda {RAID} 2\\n"));
        until(&places, &mut service, |text| {
            text.contains(": failing: lost\n")
        });
        // It failed while the computer was suspended, so it took long by the
        // clock. That is not silence, and the next hour it is asked again.
        answer("not known: it was asked, and that failed\\n");
        fs::write(&places.uptime, "4000.00 1.00\n").unwrap();
        service.step(&places, at(0)).unwrap();
        fs::write(&places.uptime, "7000.00 1.00\n").unwrap();
        until(&places, &mut service, |text| {
            text.contains(": failing: lost; now not known: it was asked, and that failed\n")
        });
        assert_eq!(service.disks[0].members[0].device, 2);
        answer("not known: no answer\\nsilent\\n");
        fs::write(&places.uptime, "11000.00 1.00\n").unwrap();
        until(&places, &mut service, |text| {
            text.contains(": failing: lost; now not known: no answer\n")
        });
        assert_eq!(starts(), 3);
        // Its members are still known, as is that it is not to be asked.
        fs::write(&places.uptime, "99000.00 1.00\n").unwrap();
        assert!(!service.step(&places, at(0)).unwrap());
        assert_eq!(starts(), 3);
        assert_eq!(service.disks[0].members[0].device, 2);
        // A service that starts anew asks it, and knows only what it says.
        let mut service = Service::default();
        until(&places, &mut service, |text| {
            text.contains("S1: not known: no answer\n")
        });
        assert_eq!(starts(), 4);
    }

    #[test]
    fn silence_is_told_by_the_kernels_patience_and_keeps_a_verdict() {
        struct Stuck(Sata, io::ErrorKind, Ata);
        impl Ask for Stuck {
            fn nvme(&self) -> io::Result<[u8; PAGE]> {
                Err(self.1.into())
            }
            fn ata(&self, what: Ata) -> io::Result<Reply> {
                if what == self.2 {
                    return Err(self.1.into());
                }
                self.0.ata(what)
            }
        }
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let root = dir.path();
        let about_to_fail = described(0x50, 0, 0xf4, 0x2c);
        for (kind, at, status, told) in [
            (
                io::ErrorKind::TimedOut,
                Ata::Data,
                about_to_fail,
                "failing: it says itself that it is about to fail; it did not answer within",
            ),
            (
                io::ErrorKind::TimedOut,
                Ata::Data,
                sound(),
                "not known: it did not answer within a minute, and is not asked again",
            ),
            (
                io::ErrorKind::Other,
                Ata::Data,
                sound(),
                "healthy: its counts could not be read",
            ),
        ] {
            let verdict = ata(&Stuck(sata(status, None), kind, at)).unwrap().unwrap();
            assert!(verdict.line().starts_with(told), "{}", verdict.line());
            assert_eq!(verdict.silent, kind == io::ErrorKind::TimedOut);
            assert_eq!(verdict.partial, kind != io::ErrorKind::TimedOut);
        }

        // A disk that took the name of another one is not asked at all.
        let places = places(root);
        disk(&places, "nvme0n1", "2");
        let entry = places.sys.join("nvme0n1");
        let other = question(&entry, ("nvme0n1", "1"), || -> Sata {
            panic!("another disk was asked")
        });
        assert!(other.unwrap_err().contains("exchanged"));
        for kind in [io::ErrorKind::TimedOut, io::ErrorKind::Other] {
            let ask = || Stuck(sata(sound(), None), kind, Ata::Power);
            let verdict = question(&entry, ("nvme0n1", "2"), ask).unwrap().unwrap();
            assert_eq!(verdict.state, State::Unknown);
            assert_eq!(verdict.silent, kind == io::ErrorKind::TimedOut);
        }
    }

    #[test]
    fn an_old_report_waits_for_a_computer_that_woke_up() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let mut places = places(dir.path());
        places.grace = Duration::from_millis(400);
        publish(&places, "disk health:\n  old\n", 100).unwrap();
        fs::write(&places.uptime, "9000.00 1.00\n").unwrap();
        let text = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(100));
                publish(&places, "disk health:\n  new\n", 9000).unwrap();
            });
            told_status(&places)
        });
        assert_eq!(text, "disk health:\n  new\n");
    }

    #[test]
    fn a_report_that_no_service_writes_is_not_read_whole() {
        let dir = td_fs::TempDir::new("td-disks-health").unwrap();
        let places = places(dir.path());
        publish(&places, &"x".repeat(1 << 20), 100).unwrap();
        assert!(told_status(&places).contains("its report cannot be read"));
    }
}
