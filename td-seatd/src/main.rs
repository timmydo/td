#![forbid(unsafe_code)]

#[allow(dead_code, reason = "render discovery formats paths in caller storage")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-alloc/src/lib.rs")]
mod allocation;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-fido/src/hid_descriptor.rs"
)]
mod hid_descriptor;
mod power;
#[allow(dead_code, reason = "the jail also needs the PCI path and minor")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/render_node.rs"
)]
mod render_node;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-fido/shared/security_key.rs"
)]
mod security_key;
#[allow(
    dead_code,
    reason = "the seat needs only the reserved group and open flag"
)]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/workload_accounts.rs"
)]
mod workload_accounts;

use std::collections::BTreeSet;
use std::env;
use std::fs::{self, File, FileType, Metadata, Permissions};
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{
    self as unix_fs, DirEntryExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{self, Command};
use std::time::{Duration, Instant};
// The name the shared key check reads device numbers under.
use td_fs as device;

const FRAMEBUFFER: &str = "/dev/fb0";
/// Where the DRM cards are. Optional: a machine whose only display is a legacy
/// firmware framebuffer has none.
const DRI_DIR: &str = "/dev/dri";
/// What the kernel says of each card's connectors.
const DRM_CLASS: &str = "/sys/class/drm";
/// The root-owned link naming the card the compositor is to drive.
const CARD_LINK: &str = "/run/td-seat-card";
/// Cards a walk considers. The DRM core numbers primary nodes below 64.
const MAX_CARDS: usize = 64;
/// The name vgem's device registers under: the dmabuf boot check's GPU
/// stand-in, built into every kernel, whose nodes only root opens.
const VGEM: &str = "vgem";
const INPUT_DIR: &str = "/dev/input";
const SOUND_DIR: &str = "/dev/snd";
const MAX_PLAYBACK_DEVICES: usize = 64;
/// ALSA's most cards (`SNDRV_CARDS`), each with one control node.
const MAX_CONTROL_DEVICES: usize = 32;
const RUNTIME_BASE: &str = "/run/user";
const AUDIO_RUNTIME: &str = "/run/td-audio";
/// Where the audio daemon keeps what the human set across restarts
/// (applications/audio.md#the-daemon-and-its-account): its own, made by root before each start.
const AUDIO_STATE: &str = "/var/lib/td-audio";
const COMPOSITOR_RUNTIME_NAME: &str = "td-compositor";
const READY_MARKER: &str = "TD-SEAT-READY";
const PRIVATE_DEVICES_MARKER: &str = "TD-COMPOSITOR-DEVICES-PRIVATE";
/// The input core's character-device major (`INPUT_MAJOR`).
const INPUT_MAJOR: u64 = 13;
/// ALSA's character-device major (`CONFIG_SND_MAJOR`).
const SOUND_MAJOR: u64 = 116;
/// How often `watch` reads `/dev/input` and `/dev/snd`
/// (td-compositor/DESIGN.md, "Input hotplug"; applications/audio.md#the-daemon-and-its-account).
const WATCH_PERIOD: Duration = Duration::from_millis(250);
/// `/dev/input` entries a watch tick handles, in read order: the input
/// core allots at most 1024 character devices.
const INPUT_DIRECTORY_ENTRIES: usize = 2048;
/// `/dev/snd` entries a watch tick handles, in read order: ALSA allots
/// 256 minors.
const SOUND_DIRECTORY_ENTRIES: usize = 1024;

/// A kind of node root assigns: its names, its character major, and how
/// much of its directory one watch tick handles.
#[derive(Clone, Copy)]
struct NodeClass {
    name: fn(&str) -> bool,
    major: u64,
    /// What a node of another major is not, for its refusal.
    device: &'static str,
    /// Its nodes, for the cap's report.
    nodes: &'static str,
    entries: usize,
    most: usize,
    /// Whether a missing directory is an empty one: devtmpfs creates
    /// `/dev/snd` with the first sound card and removes it with the last.
    may_be_absent: bool,
}

/// `/dev/input/eventN`, the compositor's.
const INPUT_NODES: NodeClass = NodeClass {
    name: event_name,
    major: INPUT_MAJOR,
    device: "an input device",
    nodes: "event nodes",
    entries: INPUT_DIRECTORY_ENTRIES,
    most: INPUT_DIRECTORY_ENTRIES,
    may_be_absent: false,
};

/// `/dev/snd/pcmC<card>D<device>p`, the audio account's.
const PLAYBACK_NODES: NodeClass = NodeClass {
    name: playback_name,
    major: SOUND_MAJOR,
    device: "a sound device",
    nodes: "playback devices",
    entries: SOUND_DIRECTORY_ENTRIES,
    most: MAX_PLAYBACK_DEVICES,
    may_be_absent: true,
};

const CAPTURE_NODES: NodeClass = NodeClass {
    name: |name| pcm_name(name, 'c'),
    nodes: "capture devices",
    ..PLAYBACK_NODES
};

/// `/dev/snd/controlC<card>`, the audio account's: the card mixer td-audio
/// sets its output stage through (applications/audio.md#reaching-the-hardware, "The card's mixer").
const CONTROL_NODES: NodeClass = NodeClass {
    name: control_name,
    major: SOUND_MAJOR,
    device: "a sound device",
    nodes: "card control devices",
    entries: SOUND_DIRECTORY_ENTRIES,
    most: MAX_CONTROL_DEVICES,
    may_be_absent: true,
};

fn usage() -> String {
    "usage: td-seatd assign --uid UID --gid GID --compositor-uid UID --audio-uid UID --audio-gid GID | \
     td-seatd probe --uid UID --gid GID --compositor-uid UID --audio-uid UID --audio-gid GID | \
     td-seatd probe-access --uid UID --gid GID --compositor-uid UID --audio-uid UID --audio-gid GID | \
     td-seatd watch --uid UID --gid GID --compositor-uid UID --audio-uid UID --audio-gid GID | \
     td-seatd assign-kvm GID | \
     td-seatd exec-audio --uid UID --gid GID --compositor-uid UID --audio-uid UID --audio-gid GID \
     -- PROGRAM [ARG...] | \
     td-seatd selftest"
        .into()
}

#[derive(Clone, Copy)]
struct Account {
    uid: u32,
    gid: u32,
}

#[derive(Clone, Copy)]
struct Assignment {
    seat: Account,
    compositor: Account,
    audio: Account,
}

struct AudioExec<'a> {
    assignment: Assignment,
    program: &'a str,
    arguments: &'a [String],
}

fn parse_assignment(args: &[String]) -> Result<Assignment, String> {
    let mut uid = None;
    let mut gid = None;
    let mut compositor_uid = None;
    let mut audio_uid = None;
    let mut audio_gid = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args
            .get(index)
            .ok_or_else(|| "missing account flag".to_string())?;
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag.as_str() {
            "--uid" if uid.is_none() => {
                uid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid uid '{value}'"))?,
                );
            }
            "--gid" if gid.is_none() => {
                gid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid gid '{value}'"))?,
                );
            }
            "--compositor-uid" if compositor_uid.is_none() => {
                let service_uid = value.parse::<u32>().map_err(|_| "invalid compositor uid")?;
                if !(1..=999).contains(&service_uid) || service_uid.to_string() != *value {
                    return Err("compositor uid must be a canonical service identity".into());
                }
                compositor_uid = Some(service_uid);
            }
            "--audio-uid" if audio_uid.is_none() => {
                audio_uid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid audio uid '{value}'"))?,
                );
            }
            "--audio-gid" if audio_gid.is_none() => {
                audio_gid = Some(
                    value
                        .parse::<u32>()
                        .map_err(|_| format!("invalid audio gid '{value}'"))?,
                );
            }
            "--uid" | "--gid" | "--compositor-uid" | "--audio-uid" | "--audio-gid" => {
                return Err(format!("duplicate flag '{flag}'"))
            }
            _ => return Err(format!("unrecognised argument '{flag}'")),
        }
        index += 2;
    }
    let uid = uid.ok_or_else(|| "--uid is required".to_string())?;
    let gid = gid.ok_or_else(|| "--gid is required".to_string())?;
    let compositor_uid = compositor_uid.ok_or("--compositor-uid is required")?;
    let audio_uid = audio_uid.ok_or_else(|| "--audio-uid is required".to_string())?;
    let audio_gid = audio_gid.ok_or_else(|| "--audio-gid is required".to_string())?;
    if uid == 0 || gid == 0 || audio_uid == 0 || audio_gid == 0 {
        return Err("the graphical and audio identities must not use uid or gid 0".into());
    }
    if [gid, compositor_uid, audio_gid].contains(&workload_accounts::RENDER_GID) {
        return Err("seat identities cannot use the render group".into());
    }
    if uid == audio_uid
        || gid == audio_gid
        || uid == compositor_uid
        || gid == compositor_uid
        || audio_uid == compositor_uid
        || audio_gid == compositor_uid
    {
        return Err("the human, compositor and audio identities must be distinct".into());
    }
    Ok(Assignment {
        seat: Account { uid, gid },
        compositor: Account {
            uid: compositor_uid,
            gid: compositor_uid,
        },
        audio: Account {
            uid: audio_uid,
            gid: audio_gid,
        },
    })
}

fn parse_audio_exec(args: &[String]) -> Result<AudioExec<'_>, String> {
    let separator = args
        .iter()
        .position(|argument| argument == "--")
        .ok_or_else(|| "exec-audio requires `--` before the program".to_string())?;
    let assignment = parse_assignment(args.get(..separator).ok_or_else(usage)?)?;
    let command = args
        .get(separator + 1..)
        .ok_or_else(|| "exec-audio requires a program after `--`".to_string())?;
    let (program, arguments) = command
        .split_first()
        .ok_or_else(|| "exec-audio requires a program after `--`".to_string())?;
    if !program.starts_with('/') || program.ends_with('/') {
        return Err("exec-audio requires an absolute program path with a basename".into());
    }
    Ok(AudioExec {
        assignment,
        program,
        arguments,
    })
}

fn event_name(name: &str) -> bool {
    name.strip_prefix("event")
        .is_some_and(|tail| !tail.is_empty() && tail.bytes().all(|byte| byte.is_ascii_digit()))
}

fn input_paths(input_dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = fs::read_dir(input_dir)
        .map_err(|e| format!("read input directory {}: {e}", input_dir.display()))?;
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("read input directory entry: {e}"))?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if event_name(name) {
            paths.push(entry.path());
        }
    }
    paths.sort();
    if paths.is_empty() {
        return Err(format!(
            "{} contains no evdev event nodes",
            input_dir.display()
        ));
    }
    Ok(paths)
}

/// Only the named td channel is delegated; other virtio ports stay private
/// to their original owner. Sysfs is kernel-owned, /dev is root-owned.
fn vm_port(sys: &Path, dev: &Path) -> Result<Option<PathBuf>, String> {
    let entries = match fs::read_dir(sys) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("inspect VM ports: {e}")),
    };
    let mut found = None;
    for (index, entry) in entries.enumerate() {
        if index >= 64 {
            return Err("too many virtio ports".into());
        }
        let entry = entry.map_err(|e| e.to_string())?;
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if !name
            .strip_prefix("vport")
            .and_then(|s| s.split_once('p'))
            .is_some_and(|(a, b)| decimal_component(a) && decimal_component(b))
        {
            continue;
        }
        let mut value = String::new();
        let file = match File::open(entry.path().join("name")) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("read virtio port name: {e}")),
        };
        file.take(129)
            .read_to_string(&mut value)
            .map_err(|e| e.to_string())?;
        if value == "org.td.vm.1\n" {
            if found.is_some() {
                return Err("duplicate td VM bridge ports".into());
            }
            found = Some(dev.join(name));
        }
    }
    Ok(found)
}

fn wait_vm_port(sys: &Path, dev: &Path, timeout: Duration) -> Result<Option<PathBuf>, String> {
    let deadline = Instant::now() + timeout;
    loop {
        let found = vm_port(sys, dev)?;
        if found.is_some() || Instant::now() >= deadline {
            return Ok(found);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn assign_vm_port(runtime: &Path, account: Account) -> Result<(), String> {
    // The kernel receives a port's name after probing its device.
    let result = wait_vm_port(
        Path::new("/sys/class/virtio-ports"),
        Path::new("/dev"),
        Duration::from_secs(2),
    )
    .and_then(|path| assign_vm_port_path(runtime, account, path.as_deref(), true));
    optional_vm_assignment(runtime, account, result)
}

fn optional_vm_assignment(
    runtime: &Path,
    account: Account,
    result: Result<(), String>,
) -> Result<(), String> {
    if let Err(error) = result {
        // Disable the optional channel before admitting the ordinary desktop.
        assign_vm_port_path(runtime, account, None, true)?;
        eprintln!("td-seatd: optional VM bridge unavailable: {error}");
    }
    Ok(())
}

fn assign_vm_port_path(
    runtime: &Path,
    account: Account,
    path: Option<&Path>,
    require_char: bool,
) -> Result<(), String> {
    let record = runtime.join("vm-port");
    let Some(path) = path else {
        return match fs::remove_file(&record) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("clear VM port assignment: {e}")),
        };
    };
    let existing = match fs::symlink_metadata(&record) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(format!("inspect VM port assignment: {e}")),
    };
    if existing {
        checked_metadata(&record, false)?;
        verify_owner_mode(&record, account, 0o600)?;
        let mut current = Vec::new();
        File::open(&record)
            .map_err(|e| e.to_string())?
            .take(129)
            .read_to_end(&mut current)
            .map_err(|e| e.to_string())?;
        if current == path.as_os_str().as_encoded_bytes() {
            return assign_path(path, account, require_char);
        }
        return Err("VM port assignment changed; restart the deployment".into());
    }
    assign_path(path, account, require_char)?;
    let mut options = fs::OpenOptions::new();
    let mut file = options
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&record)
        .map_err(|e| format!("publish VM port assignment: {e}"))?;
    file.write_all(path.as_os_str().as_encoded_bytes())
        .map_err(|e| e.to_string())?;
    assign_path(&record, account, false)
}

fn decimal_component(value: &str) -> bool {
    !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit())
}

/// The playback PCM nodes `td-audio` is allowed to open.
///
/// Capture has a separate scan so its count cannot displace playback.
fn playback_name(name: &str) -> bool {
    pcm_name(name, 'p')
}

fn pcm_name(name: &str, direction: char) -> bool {
    let Some(rest) = name.strip_prefix("pcmC") else {
        return false;
    };
    let Some((card, rest)) = rest.split_once('D') else {
        return false;
    };
    let Some(device) = rest.strip_suffix(direction) else {
        return false;
    };
    decimal_component(card) && decimal_component(device)
}

/// The card control nodes `td-audio` is allowed to open: its card mixer
/// sets the output stage's gain and switches, which a codec boots muted.
fn control_name(name: &str) -> bool {
    name.strip_prefix("controlC").is_some_and(decimal_component)
}

/// The nodes of `class` in `sound_dir`, sorted; more than the class's cap
/// is refused, as a boot scan must handle every one.
fn sound_paths(sound_dir: &Path, class: NodeClass) -> Result<Vec<PathBuf>, String> {
    let entries = match fs::read_dir(sound_dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => {
            return Err(format!(
                "read sound directory {}: {error}",
                sound_dir.display()
            ));
        }
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|error| format!("read sound directory entry: {error}"))?;
        let name = entry.file_name();
        if name.to_str().is_some_and(class.name) {
            if paths.len() >= class.most {
                return Err(format!(
                    "{} has more than {} {}",
                    sound_dir.display(),
                    class.most,
                    class.nodes
                ));
            }
            paths.push(entry.path());
        }
    }
    paths.sort();
    Ok(paths)
}

fn checked_metadata(path: &Path, require_char: bool) -> Result<Metadata, String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let kind: FileType = metadata.file_type();
    if kind.is_symlink() {
        return Err(format!("refusing symlink {}", path.display()));
    }
    if require_char && !kind.is_char_device() {
        return Err(format!("{} is not a character device", path.display()));
    }
    if !require_char && !kind.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    Ok(metadata)
}

fn assign_path(path: &Path, account: Account, require_char: bool) -> Result<(), String> {
    checked_metadata(path, require_char)?;
    unix_fs::lchown(path, Some(account.uid), Some(account.gid))
        .map_err(|e| format!("lchown {}: {e}", path.display()))?;
    fs::set_permissions(path, Permissions::from_mode(0o600))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    verify_owner_mode(path, account, 0o600)
}

#[derive(Debug)]
enum RenderError {
    Node(&'static str),
    Io(io::Error),
}

impl From<io::Error> for RenderError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Node(reason) => out.write_str(reason),
            Self::Io(error) => error.fmt(out),
        }
    }
}

/// Pin without opening the driver. Both changes follow the descriptor
/// even if devtmpfs reuses the minor between discovery and assignment.
fn render_access(
    path: &Path,
    assign: bool,
    account: Account,
    matches: impl Fn(&Metadata) -> bool,
) -> Result<(), RenderError> {
    use RenderError::Node;
    const O_PATH: i32 = 0o10_000_000;
    let handle = File::options()
        .read(true)
        .custom_flags(O_PATH | workload_accounts::O_NOFOLLOW)
        .open(path)?;
    let node = handle.metadata()?;
    if node.is_symlink() || !matches(&node) {
        return Err(Node("device changed before assignment"));
    }
    if node.uid() != account.uid || (node.gid() != 0 && node.gid() != account.gid) {
        return Err(Node("unexpected owner or group"));
    }
    let granted = |m: &Metadata| {
        matches(m) && m.uid() == account.uid && m.gid() == account.gid && m.mode() & 0o7777 == 0o660
    };
    if !granted(&node) {
        if !assign {
            return Err(Node("render access is not assigned"));
        }
        if node.mode() & 0o7777 != 0o600 {
            return Err(Node("unexpected initial mode"));
        }
        let mut storage = [0; 48];
        let pinned = allocation::format_into(
            &mut storage,
            format_args!("/proc/self/fd/{}", handle.as_raw_fd()),
        )
        .map_err(|_| Node("descriptor path too long"))?;
        unix_fs::chown(pinned, None, Some(account.gid))?;
        fs::set_permissions(pinned, Permissions::from_mode(0o660))?;
    }
    if !granted(&fs::symlink_metadata(path)?) {
        return Err(Node("device or permissions changed at readback"));
    }
    Ok(())
}

fn kvm_gid(args: &[String]) -> Option<u32> {
    let [_, gid] = args else {
        return None;
    };
    gid.parse()
        .ok()
        .filter(|gid| (1..u32::MAX).contains(gid) && *gid != workload_accounts::RENDER_GID)
}

/// Refuses a symlink or anything but a character device of the class's
/// major, and changes nothing. `require_char: false` is the scratch-tree
/// tests' regular-file seam, and the only path that skips the major check.
fn class_node(path: &Path, class: NodeClass, require_char: bool) -> Result<Metadata, String> {
    let metadata = checked_metadata(path, require_char)?;
    let major = td_fs::device_numbers(metadata.rdev()).0;
    if require_char && major != class.major {
        return Err(format!(
            "{} is character major {major}, not {}",
            path.display(),
            class.device
        ));
    }
    Ok(metadata)
}

/// The boot node assignment, shared by `assign`, `exec-audio` and
/// `watch`: `class_node`, then `lchown` to the account, `chmod` 0600 and
/// verify. Answers the metadata the check passed.
fn assign_node(
    path: &Path,
    class: NodeClass,
    account: Account,
    require_char: bool,
) -> Result<Metadata, String> {
    let node = class_node(path, class, require_char)?;
    assign_path(path, account, require_char)?;
    Ok(node)
}

/// Whether a node of the class already has the boot assignment.
fn assigned_node(
    metadata: &Metadata,
    class: NodeClass,
    account: Account,
    require_char: bool,
) -> bool {
    let kind = metadata.file_type();
    let node = if require_char {
        kind.is_char_device() && td_fs::device_numbers(metadata.rdev()).0 == class.major
    } else {
        kind.is_file()
    };
    node && metadata.uid() == account.uid
        && metadata.gid() == account.gid
        && metadata.permissions().mode() & 0o7777 == 0o600
}

/// What the watch last found of a class's directory itself.
#[derive(Clone, Copy, Default, Debug, PartialEq, Eq)]
enum Listing {
    #[default]
    Read,
    Unreadable,
    Overflowing,
}

/// One class's `td-seatd watch` state: the inodes whose assignment and
/// whose failure it has said, pruned each tick to those still present, and
/// the listing it last found, said on each change to a failure.
#[derive(Default)]
struct NodeWatch {
    assigned: BTreeSet<u64>,
    reported: BTreeSet<u64>,
    listing: Listing,
}

impl NodeWatch {
    /// One tick: gives each node of the class in `dir` that is not already
    /// the account's the boot assignment. Answers what it assigned and what
    /// failed, each said once per inode.
    fn tick(
        &mut self,
        dir: &Path,
        class: NodeClass,
        account: Account,
        require_char: bool,
    ) -> (Vec<String>, Vec<String>) {
        let mut assigned = Vec::new();
        let mut said = Vec::new();
        let entries = match fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(error) if class.may_be_absent && error.kind() == std::io::ErrorKind::NotFound => {
                self.listing = Listing::Read;
                self.assigned.clear();
                self.reported.clear();
                return (assigned, said);
            }
            Err(error) => {
                self.found(Listing::Unreadable, &mut said, || {
                    format!("read {}: {error}", dir.display())
                });
                return (assigned, said);
            }
        };
        let mut present = BTreeSet::new();
        let mut listing = Listing::Read;
        let mut failure = String::new();
        // The cap a cut listing met, said only on a transition.
        let mut cap = (class.entries, "entries");
        let mut nodes = 0;
        for (index, entry) in entries.enumerate() {
            if index >= class.entries {
                listing = Listing::Overflowing;
                break;
            }
            // std ends the listing after an error, so the rest waits.
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    listing = Listing::Unreadable;
                    failure = format!("read {}: {error}", dir.display());
                    break;
                }
            };
            if !entry.file_name().to_str().is_some_and(class.name) {
                continue;
            }
            if nodes >= class.most {
                listing = Listing::Overflowing;
                cap = (class.most, class.nodes);
                break;
            }
            nodes += 1;
            let path = entry.path();
            let inode = entry.ino();
            present.insert(inode);
            match fs::symlink_metadata(&path) {
                Ok(metadata) if assigned_node(&metadata, class, account, require_char) => {
                    continue;
                }
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
                _ => {}
            }
            match assign_node(&path, class, account, require_char) {
                Ok(node) => {
                    if self.assigned.insert(inode) {
                        let (major, minor) = td_fs::device_numbers(node.rdev());
                        assigned.push(format!(
                            "assigned {}, device {major}:{minor}, inode {}",
                            path.display(),
                            node.ino()
                        ));
                    }
                }
                // Removed meanwhile, or assigned after all: nothing to say.
                Err(_) if settled(&path, class, account, require_char) => {}
                Err(error) => {
                    if self.reported.insert(inode) {
                        said.push(error);
                    }
                }
            }
        }
        self.found(listing, &mut said, || match listing {
            Listing::Overflowing => format!(
                "{} has more than {} {}; handling the first",
                dir.display(),
                cap.0,
                cap.1
            ),
            _ => failure,
        });
        // A cut listing is no evidence of what is gone.
        if listing == Listing::Read {
            self.assigned.retain(|inode| present.contains(inode));
            self.reported.retain(|inode| present.contains(inode));
        }
        (assigned, said)
    }

    /// Records the listing found, saying a failure the first tick it is
    /// found after any other.
    fn found(&mut self, listing: Listing, said: &mut Vec<String>, say: impl FnOnce() -> String) {
        if listing != Listing::Read && listing != self.listing {
            said.push(say());
        }
        self.listing = listing;
    }
}

/// Whether a node whose assignment failed is gone or assigned after all.
fn settled(path: &Path, class: NodeClass, account: Account, require_char: bool) -> bool {
    match fs::symlink_metadata(path) {
        Ok(metadata) => assigned_node(&metadata, class, account, require_char),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

/// Ticks a node is tried for before it is left alone until it is replaced.
const KEY_TRIES: u8 = 8;

/// What `KeyWatch` reads of a node that is there.
#[derive(Clone, Copy)]
struct KeyNode {
    inode: u64,
    granted: bool,
}

/// `td-seatd watch`'s security keys: each FIDO node gets the browser key
/// group whenever it is plugged in (WORKLOADS.md, "Browser hardware
/// security keys"). Each number holds the inode last tried and how often.
struct KeyWatch([(u64, u8); 256]);

impl KeyWatch {
    fn tick(
        &mut self,
        node: impl Fn(u8) -> Option<KeyNode>,
        mut grant: impl FnMut(u8) -> io::Result<bool>,
        mut say: impl FnMut(std::fmt::Arguments<'_>),
    ) {
        for (index, seen) in (0..=u8::MAX).zip(self.0.iter_mut()) {
            let Some(now) = node(index) else {
                *seen = (0, 0);
                continue;
            };
            if seen.0 != now.inode {
                *seen = (now.inode, 0);
            }
            if now.granted || seen.1 >= KEY_TRIES {
                continue;
            }
            seen.1 += 1;
            match grant(index) {
                Ok(true) => say(format_args!("/dev/hidraw{index} is a browser's key")),
                Ok(false) => {}
                Err(error) if seen.1 == KEY_TRIES => {
                    say(format_args!("grant /dev/hidraw{index}: {error}"));
                }
                Err(_) => {}
            }
        }
    }
}

fn key_node(index: u8) -> Option<KeyNode> {
    let mut storage = [0; 16];
    let path = allocation::format_into(&mut storage, format_args!("/dev/hidraw{index}")).ok()?;
    let node = fs::symlink_metadata(path).ok()?;
    Some(KeyNode {
        inode: node.ino(),
        granted: node.gid() == hid_descriptor::BROWSER_KEY_GROUP && node.mode() & 0o7777 == 0o660,
    })
}

/// `td-seatd watch` (td-compositor/DESIGN.md, "Input hotplug";
/// applications/audio.md#the-daemon-and-its-account): every 250 ms, the boot node assignment for
/// each event node, playback node and card control node that appears after the `[seat]` oneshot.
/// It also gives each security key to the browser key group.
/// Nothing it meets ends it.
fn watch(assignment: Assignment) -> Result<(), String> {
    power::start();
    let mut input = NodeWatch::default();
    let mut playback = NodeWatch::default();
    let mut capture = NodeWatch::default();
    let mut control = NodeWatch::default();
    let mut keys = KeyWatch([(0, 0); 256]);
    loop {
        let (assigned, said) = input.tick(
            Path::new(INPUT_DIR),
            INPUT_NODES,
            assignment.compositor,
            true,
        );
        let (late, failed) =
            playback.tick(Path::new(SOUND_DIR), PLAYBACK_NODES, assignment.audio, true);
        let (cards, refused) =
            control.tick(Path::new(SOUND_DIR), CONTROL_NODES, assignment.audio, true);
        let (microphones, unavailable) =
            capture.tick(Path::new(SOUND_DIR), CAPTURE_NODES, assignment.audio, true);
        for line in assigned
            .into_iter()
            .chain(said)
            .chain(late)
            .chain(failed)
            .chain(cards)
            .chain(refused)
            .chain(microphones)
            .chain(unavailable)
        {
            let _ = writeln!(std::io::stderr().lock(), "td-seatd: watch: {line}");
        }
        keys.tick(key_node, security_key::grant, |line| {
            let _ = writeln!(std::io::stderr().lock(), "td-seatd: watch: {line}");
        });
        std::thread::sleep(WATCH_PERIOD);
    }
}

fn verify_owner_mode(path: &Path, account: Account, mode: u32) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    let actual_mode = metadata.permissions().mode() & 0o7777;
    if metadata.uid() != account.uid || metadata.gid() != account.gid || actual_mode != mode {
        return Err(format!(
            "{} is {:04o} {}:{}, expected {:04o} {}:{}",
            path.display(),
            actual_mode,
            metadata.uid(),
            metadata.gid(),
            mode,
            account.uid,
            account.gid
        ));
    }
    Ok(())
}

fn verify_runtime_base(path: &Path, require_root: bool) -> Result<(), String> {
    let metadata =
        fs::symlink_metadata(path).map_err(|e| format!("stat {}: {e}", path.display()))?;
    if !metadata.file_type().is_dir() {
        return Err(format!("{} is not a directory", path.display()));
    }
    let mode = metadata.permissions().mode() & 0o7777;
    if mode != 0o755 {
        return Err(format!("{} is {mode:04o}, expected 0755", path.display()));
    }
    if require_root && (metadata.uid() != 0 || metadata.gid() != 0) {
        return Err(format!(
            "{} is owned by {}:{}, expected root:root",
            path.display(),
            metadata.uid(),
            metadata.gid()
        ));
    }
    Ok(())
}

fn prepare_runtime_base(path: &Path, require_root: bool) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(format!("{} exists but is not a directory", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|create| format!("mkdir {}: {create}", path.display()))?;
        }
        Err(e) => return Err(format!("stat {}: {e}", path.display())),
    }
    fs::set_permissions(path, Permissions::from_mode(0o755))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    verify_runtime_base(path, require_root)
}

fn prepare_owned_runtime(path: &Path, account: Account, mode: u32) -> Result<(), String> {
    match fs::symlink_metadata(path) {
        Ok(metadata) if metadata.file_type().is_dir() => {}
        Ok(_) => return Err(format!("{} exists but is not a directory", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir(path).map_err(|create| format!("mkdir {}: {create}", path.display()))?;
        }
        Err(e) => return Err(format!("stat {}: {e}", path.display())),
    }
    unix_fs::lchown(path, Some(account.uid), Some(account.gid))
        .map_err(|e| format!("lchown {}: {e}", path.display()))?;
    fs::set_permissions(path, Permissions::from_mode(mode))
        .map_err(|e| format!("chmod {}: {e}", path.display()))?;
    verify_owner_mode(path, account, mode)
}

fn prepare_runtime(path: &Path, account: Account, require_root_base: bool) -> Result<(), String> {
    let base = path
        .parent()
        .ok_or_else(|| format!("runtime path {} has no parent", path.display()))?;
    prepare_runtime_base(base, require_root_base)?;
    prepare_owned_runtime(path, account, 0o700)
}

fn prepare_audio_runtime(
    path: &Path,
    account: Account,
    require_root_base: bool,
) -> Result<(), String> {
    prepare_audio_directory(path, account, 0o755, require_root_base)
}

/// One of the audio account's directories, `mode`, beneath a root-owned
/// 0755 parent.
fn prepare_audio_directory(
    path: &Path,
    account: Account,
    mode: u32,
    require_root_base: bool,
) -> Result<(), String> {
    let base = path
        .parent()
        .ok_or_else(|| format!("audio directory {} has no parent", path.display()))?;
    verify_runtime_base(base, require_root_base)?;
    prepare_owned_runtime(path, account, mode)
}

/// The audio account's state directory, mode 0700, beneath a root-owned
/// 0755 parent: made if missing, and its owner and mode put back if not;
/// anything there but a directory is refused, a symlink included.
fn prepare_audio_state(
    path: &Path,
    account: Account,
    require_root_base: bool,
) -> Result<(), String> {
    prepare_audio_directory(path, account, 0o700, require_root_base)
}

fn compositor_runtime(human_runtime: &Path) -> Result<PathBuf, String> {
    shared_runtime(human_runtime, COMPOSITOR_RUNTIME_NAME)
}

fn shared_runtime(human_runtime: &Path, name: &str) -> Result<PathBuf, String> {
    let owner = human_runtime
        .file_name()
        .ok_or("human runtime has no owner")?;
    let run = human_runtime
        .parent()
        .and_then(Path::parent)
        .ok_or("human runtime has no runtime root")?;
    Ok(run.join(name).join(owner))
}

fn prepare_compositor_runtime(
    path: &Path,
    account: Account,
    require_root: bool,
) -> Result<(), String> {
    let base = path.parent().ok_or("compositor runtime has no parent")?;
    let run = base
        .parent()
        .ok_or("compositor runtime has no runtime root")?;
    verify_runtime_base(run, require_root)?;
    prepare_runtime_base(base, require_root)?;
    prepare_owned_runtime(path, account, 0o755)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counts {
    card: bool,
    inputs: usize,
    playback: usize,
    controls: usize,
}

/// The display nodes the compositor is given: the framebuffer it draws
/// through today, and the DRM card behind it when there is one.
#[derive(Clone, Copy)]
struct Display<'a> {
    framebuffer: &'a Path,
    card: &'a Path,
}

/// Whether an optional device node exists. Only absence is optional; any
/// other lookup failure refuses, as a required node's would.
fn present(path: &Path) -> Result<bool, String> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("stat {}: {e}", path.display())),
    }
}

/// Each `cardN` node under `dri`, in number order.
fn card_nodes(dri: &Path) -> Result<Vec<PathBuf>, String> {
    drm_nodes(dri, "card")
}

/// Each `renderDN` node under `dri`, in number order. The DRM core numbers
/// render minors from 128, as many as it numbers cards, so the same bound
/// holds; the number itself is never assumed.
fn render_nodes(dri: &Path) -> Result<Vec<PathBuf>, String> {
    drm_nodes(dri, "renderD")
}

/// Each node under `dri` named `prefix` and a number, in number order.
fn drm_nodes(dri: &Path, prefix: &str) -> Result<Vec<PathBuf>, String> {
    let entries = match fs::read_dir(dri) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("read {}: {e}", dri.display())),
    };
    let mut cards: Vec<(u32, PathBuf)> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("read {}: {e}", dri.display()))?;
        let number = entry
            .file_name()
            .to_str()
            .and_then(|name| name.strip_prefix(prefix))
            .filter(|digits| {
                digits.bytes().all(|byte| byte.is_ascii_digit())
                    && (*digits == "0" || !digits.starts_with('0'))
            })
            .and_then(|digits| digits.parse().ok());
        if let Some(number) = number {
            cards.push((number, entry.path()));
        }
    }
    cards.sort();
    cards.truncate(MAX_CARDS);
    Ok(cards.into_iter().map(|(_, path)| path).collect())
}

/// Whether any of a card's connectors reports a display.
fn has_connected_output(class: &Path, card: &str) -> bool {
    let prefix = format!("{card}-");
    let Ok(entries) = fs::read_dir(class) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry.file_name().to_string_lossy().starts_with(&prefix)
            && fs::read_to_string(entry.path().join("status"))
                .is_ok_and(|status| status.trim_end() == "connected")
    })
}

/// Whether a sysfs link resolves to something named `name`. An absent link
/// names nothing; any other failure to read it is an error, so a card whose
/// identity cannot be read is never taken for a drivable one.
fn links_to(link: &Path, name: &str) -> Result<bool, String> {
    match fs::read_link(link) {
        Ok(target) => Ok(target.file_name().is_some_and(|last| last == name)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("read {}: {e}", link.display())),
    }
}

/// Whether a card is vgem's: its device, or that device's driver, is named
/// `vgem`. vgem registers a faux device of that name, which binds the faux
/// bus's `faux_driver`, so the device's name is the spelling a current
/// kernel gives; the driver's name models a vgem bound as a driver of its
/// own, as no current kernel does, and is kept because the compositor's
/// test mode accepts both. vgem drives no display; its nodes are the dmabuf
/// boot check's, which only root opens, so it is never selected and never
/// granted.
fn is_vgem(class: &Path, card: &str) -> Result<bool, String> {
    let device = class.join(card).join("device");
    Ok(links_to(&device, VGEM)? || links_to(&device.join("driver"), VGEM)?)
}

/// The card to drive: the lowest-numbered one with a display on it, else the
/// lowest-numbered one, vgem's never. A machine's first card need not have the
/// panel: a discrete GPU can probe first, simpledrm can leave a native
/// driver's card above a number it no longer holds, and vgem can take
/// `card0`. A machine whose only card is vgem's has none to drive and falls
/// back to the framebuffer.
fn select_card(dri: &Path, class: &Path) -> Result<Option<PathBuf>, String> {
    let mut first = None;
    for card in card_nodes(dri)? {
        let Some(name) = card.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        if is_vgem(class, name)? {
            continue;
        }
        if has_connected_output(class, name) {
            return Ok(Some(card));
        }
        if first.is_none() {
            first = Some(card);
        }
    }
    Ok(first)
}

/// Name the selected card at `link`, or leave nothing there for a machine with
/// none, which is what sends the compositor to the framebuffer. The rename means
/// the link is never briefly absent, which would read as having no card.
fn publish_card(link: &Path, card: Option<&Path>) -> Result<(), String> {
    let Some(card) = card else {
        return match fs::remove_file(link) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("remove {}: {e}", link.display())),
        };
    };
    let building = link.with_extension("new");
    match fs::remove_file(&building) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("remove {}: {e}", building.display())),
    }
    unix_fs::symlink(card, &building).map_err(|e| format!("link {}: {e}", building.display()))?;
    fs::rename(&building, link).map_err(|e| format!("rename to {}: {e}", link.display()))
}

/// The card `assign` published, which is the one it granted.
fn published_card(link: &Path) -> Result<Option<PathBuf>, String> {
    match fs::read_link(link) {
        Ok(card) => Ok(Some(card)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("read {}: {e}", link.display())),
    }
}

fn assign(
    display: Display<'_>,
    input_dir: &Path,
    sound_dir: &Path,
    runtime: &Path,
    audio_runtime: &Path,
    assignment: Assignment,
    require_char: bool,
) -> Result<Counts, String> {
    prepare_runtime(runtime, assignment.seat, require_char)?;
    prepare_compositor_runtime(
        &compositor_runtime(runtime)?,
        assignment.compositor,
        require_char,
    )?;
    prepare_compositor_runtime(
        &shared_runtime(runtime, "td-guest")?,
        assignment.seat,
        require_char,
    )?;
    prepare_audio_runtime(audio_runtime, assignment.audio, require_char)?;
    assign_path(display.framebuffer, assignment.compositor, require_char)?;
    let card = if present(display.card)? {
        assign_path(display.card, assignment.compositor, require_char)?;
        true
    } else {
        false
    };
    let inputs = input_paths(input_dir)?;
    for path in &inputs {
        assign_node(path, INPUT_NODES, assignment.compositor, require_char)?;
    }
    let (playback, controls) = assign_audio(sound_dir, assignment.audio, require_char, "assign")?;
    Ok(Counts {
        card,
        inputs: inputs.len(),
        playback,
        controls,
    })
}

/// Assign playback, capture and card control nodes to the audio account.
/// Return playback and control counts. Only playback failures abort.
fn assign_audio(
    sound_dir: &Path,
    account: Account,
    require_char: bool,
    context: &str,
) -> Result<(usize, usize), String> {
    let playback = sound_paths(sound_dir, PLAYBACK_NODES)?;
    for path in &playback {
        assign_node(path, PLAYBACK_NODES, account, require_char)?;
    }
    let report_capture = |error: String| {
        let _ = writeln!(
            std::io::stderr().lock(),
            "td-seatd: {context}: capture: {error}"
        );
    };
    match sound_paths(sound_dir, CAPTURE_NODES) {
        Ok(nodes) => {
            for path in nodes {
                if let Err(error) = assign_node(&path, CAPTURE_NODES, account, require_char) {
                    report_capture(error);
                }
            }
        }
        Err(error) => report_capture(error),
    }
    let mut assigned = 0;
    let say = |error: String| {
        let _ = writeln!(
            std::io::stderr().lock(),
            "td-seatd: {context}: a card mixer stays root's: {error}"
        );
    };
    match sound_paths(sound_dir, CONTROL_NODES) {
        Ok(controls) => {
            for path in &controls {
                match assign_node(path, CONTROL_NODES, account, require_char) {
                    Ok(_) => assigned += 1,
                    Err(error) => say(error),
                }
            }
        }
        Err(error) => say(error),
    }
    Ok((playback.len(), assigned))
}

fn exec_audio(args: &[String]) -> Result<(), String> {
    let options = parse_audio_exec(args)?;
    let _assigned = assign_audio(
        Path::new(SOUND_DIR),
        options.assignment.audio,
        true,
        "exec-audio",
    )?;
    // The playback runtime is mounted wholesale inside application jails.
    let voice = Account {
        uid: options.assignment.audio.uid,
        gid: options.assignment.compositor.gid,
    };
    if let Err(error) = prepare_audio_directory(Path::new("/run/td-voice"), voice, 0o750, true) {
        let _ = writeln!(
            std::io::stderr().lock(),
            "td-seatd: exec-audio: voice: {error}"
        );
    }
    // Without it the daemon plays and keeps nothing, which it says too.
    if let Err(error) = prepare_audio_state(Path::new(AUDIO_STATE), options.assignment.audio, true)
    {
        let _ = writeln!(
            std::io::stderr().lock(),
            "td-seatd: exec-audio: nothing set on audio is kept: {error}"
        );
    }
    let error = Command::new(options.program).args(options.arguments).exec();
    Err(format!("exec {}: {error}", options.program))
}

fn probe(
    display: Display<'_>,
    input_dir: &Path,
    sound_dir: &Path,
    runtime: &Path,
    audio_runtime: &Path,
    assignment: Assignment,
    require_char: bool,
) -> Result<Counts, String> {
    verify_owner_mode(runtime, assignment.seat, 0o700)?;
    let compositor_runtime = compositor_runtime(runtime)?;
    verify_runtime_base(
        compositor_runtime
            .parent()
            .ok_or("missing compositor parent")?,
        require_char,
    )?;
    verify_owner_mode(&compositor_runtime, assignment.compositor, 0o755)?;
    let vm_runtime = shared_runtime(runtime, "td-guest")?;
    verify_runtime_base(
        vm_runtime.parent().ok_or("missing VM parent")?,
        require_char,
    )?;
    verify_owner_mode(&vm_runtime, assignment.seat, 0o755)?;
    verify_owner_mode(audio_runtime, assignment.audio, 0o755)?;
    checked_metadata(display.framebuffer, require_char)?;
    verify_owner_mode(display.framebuffer, assignment.compositor, 0o600)?;
    let card = if present(display.card)? {
        checked_metadata(display.card, require_char)?;
        verify_owner_mode(display.card, assignment.compositor, 0o600)?;
        true
    } else {
        false
    };
    let inputs = input_paths(input_dir)?;
    for path in &inputs {
        class_node(path, INPUT_NODES, require_char)?;
        verify_owner_mode(path, assignment.compositor, 0o600)?;
    }
    let playback = sound_paths(sound_dir, PLAYBACK_NODES)?;
    for path in &playback {
        class_node(path, PLAYBACK_NODES, require_char)?;
        verify_owner_mode(path, assignment.audio, 0o600)?;
    }
    // Counted, not required: a card mixer left root's costs the daemon its
    // card's output stage, which it says, never the seat.
    let controls = sound_paths(sound_dir, CONTROL_NODES)
        .unwrap_or_default()
        .iter()
        .filter(|path| {
            class_node(path, CONTROL_NODES, require_char).is_ok()
                && verify_owner_mode(path, assignment.audio, 0o600).is_ok()
        })
        .count();
    Ok(Counts {
        card,
        inputs: inputs.len(),
        playback: playback.len(),
        controls,
    })
}

fn require_human_process(status: &str, account: Account) -> Result<(), String> {
    if status.len() > 8192 {
        return Err("seat access probe status exceeds 8192 bytes".into());
    }
    if account.uid == 0 || account.gid == 0 {
        return Err("seat access probe requires the unprivileged human identity".into());
    }
    for (key, expected) in [("Uid:", account.uid), ("Gid:", account.gid)] {
        let columns = status
            .lines()
            .find_map(|line| line.strip_prefix(key))
            .ok_or("seat access probe has no kernel credentials")?;
        let fields: Vec<_> = columns.split_whitespace().collect();
        let expected = expected.to_string();
        if fields.len() != 4 || fields.iter().any(|field| *field != expected) {
            return Err("seat access probe has the wrong kernel credentials".into());
        }
    }
    Ok(())
}

fn denied_device_read(path: &Path) -> Result<(), String> {
    match File::open(path) {
        Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => Ok(()),
        Err(error) => Err(format!(
            "seat access probe could not test {}: {error}",
            path.display()
        )),
        Ok(_) => Err(format!(
            "human session can read compositor device {}",
            path.display()
        )),
    }
}

fn backlight_access(command: &str, account: Account) -> Result<(), String> {
    let Some(panel) = td_backlight::discover().map_err(|e| e.to_string())? else {
        return Ok(());
    };
    assign_backlight(&panel, command, account)
}

fn assign_backlight(
    panel: &td_backlight::Panel,
    command: &str,
    account: Account,
) -> Result<(), String> {
    let path = panel.brightness_path();
    checked_metadata(&path, false)?;
    if command == "assign" {
        unix_fs::lchown(&path, Some(account.uid), Some(account.gid)).map_err(|e| e.to_string())?;
        fs::set_permissions(&path, Permissions::from_mode(0o644)).map_err(|e| e.to_string())?;
    }
    verify_owner_mode(&path, account, 0o644)?;
    let _ = writeln!(
        std::io::stderr(),
        "td-seatd: backlight {} writable only by compositor uid {}",
        panel.directory().display(),
        account.uid
    );
    Ok(())
}

fn probe_access(assignment: Assignment) -> Result<(), String> {
    let mut status = String::new();
    File::open("/proc/self/status")
        .map_err(|e| e.to_string())?
        .take(8193)
        .read_to_string(&mut status)
        .map_err(|e| e.to_string())?;
    require_human_process(&status, assignment.seat)?;
    denied_device_read(Path::new(FRAMEBUFFER))?;
    for card in card_nodes(Path::new(DRI_DIR))? {
        denied_device_read(&card)?;
    }
    // This boot probe runs outside the graphical session's render grant.
    for render in render_nodes(Path::new(DRI_DIR))? {
        denied_device_read(&render)?;
    }
    for path in input_paths(Path::new(INPUT_DIR))? {
        denied_device_read(&path)?;
    }
    match vm_port(Path::new("/sys/class/virtio-ports"), Path::new("/dev")) {
        Ok(Some(path)) => match fs::symlink_metadata(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            _ => denied_device_read(&path)?,
        },
        Ok(None) => (),
        Err(error) => eprintln!("td-seatd: optional VM bridge privacy probe unavailable: {error}"),
    }
    writeln!(std::io::stdout().lock(), "\n{PRIVATE_DEVICES_MARKER}").map_err(|e| e.to_string())
}

fn run(args: &[String]) -> Result<(), String> {
    let command = args.first().ok_or_else(usage)?;
    if command == "selftest" {
        if args.get(1).is_some() {
            return Err(usage());
        }
        let assignment = |uid: &str, gid: &str, audio_uid: &str, audio_gid: &str| {
            parse_assignment(&[
                "--uid".into(),
                uid.into(),
                "--gid".into(),
                gid.into(),
                "--compositor-uid".into(),
                "993".into(),
                "--audio-uid".into(),
                audio_uid.into(),
                "--audio-gid".into(),
                audio_gid.into(),
            ])
        };
        if !event_name("event0")
            || event_name("event")
            || assignment("1000", "1000", "994", "994").is_err()
            || parse_assignment(&[
                "--uid".into(),
                "1000".into(),
                "--gid".into(),
                "1000".into(),
                "--audio-gid".into(),
                "994".into(),
            ])
            .is_ok()
            || parse_assignment(&[
                "--uid".into(),
                "1000".into(),
                "--gid".into(),
                "1000".into(),
                "--audio-uid".into(),
                "994".into(),
            ])
            .is_ok()
            || [
                ("0", "1000", "994", "994"),
                ("1000", "0", "994", "994"),
                ("1000", "1000", "0", "994"),
                ("1000", "1000", "994", "0"),
                ("1000", "1000", "1000", "994"),
                ("1000", "1000", "994", "1000"),
                ("1000", "983", "994", "994"),
            ]
            .into_iter()
            .any(|(uid, gid, audio_uid, audio_gid)| {
                assignment(uid, gid, audio_uid, audio_gid).is_ok()
            })
        {
            return Err("seat parser selftest failed".into());
        }
        println!("TD-SEAT-SELFTEST-OK");
        return Ok(());
    }
    if command == "exec-audio" {
        return exec_audio(args.get(1..).ok_or_else(usage)?);
    }
    let assignment = parse_assignment(args.get(1..).ok_or_else(usage)?)?;
    if command == "probe-access" {
        return probe_access(assignment);
    }
    if command == "watch" {
        return watch(assignment);
    }
    let runtime = PathBuf::from(RUNTIME_BASE).join(assignment.seat.uid.to_string());
    // Selection is `assign`'s, once a boot. A later card or display does not move
    // it, and `probe` checks what was granted rather than choosing again.
    let selected = if command == "assign" {
        select_card(Path::new(DRI_DIR), Path::new(DRM_CLASS))?
    } else {
        published_card(Path::new(CARD_LINK))?
    };
    // With none, a path that is absent for that very reason, so `assign` and
    // `probe` read no card even if one has registered since.
    let card = selected.clone().unwrap_or_else(|| PathBuf::from(CARD_LINK));
    let counts = match command.as_str() {
        "assign" => assign(
            Display {
                framebuffer: Path::new(FRAMEBUFFER),
                card: &card,
            },
            Path::new(INPUT_DIR),
            Path::new(SOUND_DIR),
            &runtime,
            Path::new(AUDIO_RUNTIME),
            assignment,
            true,
        )?,
        "probe" => probe(
            Display {
                framebuffer: Path::new(FRAMEBUFFER),
                card: &card,
            },
            Path::new(INPUT_DIR),
            Path::new(SOUND_DIR),
            &runtime,
            Path::new(AUDIO_RUNTIME),
            assignment,
            true,
        )?,
        _ => return Err(usage()),
    };
    if command == "assign" {
        publish_card(Path::new(CARD_LINK), selected.as_deref())?;
        assign_vm_port(&compositor_runtime(&runtime)?, assignment.compositor)?;
    }
    if let Some(node) = render_node::selected(assignment.compositor.uid) {
        let mut storage = [0; 64];
        let path = node.path(&mut storage);
        let account = Account {
            uid: 0,
            gid: workload_accounts::RENDER_GID,
        };
        let result = path
            .ok_or(RenderError::Node("device path too long"))
            .and_then(|path| {
                render_access(Path::new(path), command == "assign", account, |meta| {
                    node.matches(meta)
                })
            });
        if let Err(error) = result {
            let _ = writeln!(
                io::stderr(),
                "td-seatd: optional render node renderD{}: {error}",
                node.minor()
            );
        }
    }
    if let Err(error) = backlight_access(command, assignment.compositor) {
        let _ = writeln!(
            std::io::stderr(),
            "td-seatd: optional panel backlight unavailable: {error}"
        );
    }
    println!(
        "{READY_MARKER} uid={} gid={} framebuffer={} inputs={} runtime={} \
         compositor-uid={} compositor-gid={} compositor-runtime={} \
         audio-uid={} audio-gid={} audio-runtime={AUDIO_RUNTIME} audio-pcms={} \
         audio-controls={} card={}",
        assignment.seat.uid,
        assignment.seat.gid,
        FRAMEBUFFER,
        counts.inputs,
        runtime.display(),
        assignment.compositor.uid,
        assignment.compositor.gid,
        compositor_runtime(&runtime)?.display(),
        assignment.audio.uid,
        assignment.audio.gid,
        counts.playback,
        counts.controls,
        if counts.card {
            card.to_string_lossy()
        } else {
            "none".into()
        },
    );
    Ok(())
}

fn main() {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.first().map(String::as_str) == Some("assign-kvm") {
        let Some(gid) = kvm_gid(&args) else {
            eprintln!("usage: td-seatd assign-kvm GID (a valid non-root group ID)");
            process::exit(2);
        };
        if let Err(error) = td_kvm_node::assign(Path::new(td_kvm_node::DEVICE), gid) {
            eprintln!("td-seatd: assign-kvm {}: {error}", td_kvm_node::DEVICE);
            process::exit(1);
        }
        return;
    }
    if let Err(error) = run(&args) {
        eprintln!("td-seatd: {error}");
        process::exit(1);
    }
}

#[cfg(test)]
use td_fs as test_temp;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn render_access_pins_the_node_and_probe_changes_nothing() {
        let root = td_fs::TempDir::new("td-seat-render").unwrap();
        let path = root.path().join("renderD129");
        fs::write(&path, []).unwrap();
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let owner = own_account(&path);
        let inode = fs::metadata(&path).unwrap().ino();
        let same = |m: &Metadata| m.is_file() && m.ino() == inode && m.nlink() == 1;
        for mode in [0o644, 0o666, 0o2600, 0o4600] {
            fs::set_permissions(&path, Permissions::from_mode(mode)).unwrap();
            assert!(render_access(&path, true, owner, same).is_err());
            assert_eq!(fs::metadata(&path).unwrap().mode() & 0o7777, mode);
        }
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let other = Account {
            uid: owner.uid ^ 1,
            ..owner
        };
        assert!(render_access(&path, true, other, same).is_err());
        if owner.gid != 0 {
            let other = Account {
                gid: owner.gid ^ 1,
                ..owner
            };
            assert!(render_access(&path, true, other, same).is_err());
        }
        assert!(render_access(&path, false, owner, same).is_err());
        assert!(render_access(&path, true, owner, |_| false).is_err());
        verify_owner_mode(&path, owner, 0o600).unwrap();
        render_access(&path, true, owner, same).unwrap();
        verify_owner_mode(&path, owner, 0o660).unwrap();
        render_access(&path, false, owner, same).unwrap();
        render_access(&path, true, owner, same).unwrap();
        let link = root.path().join("alias");
        unix_fs::symlink(&path, &link).unwrap();
        assert!(matches!(
            render_access(&link, true, owner, |_| true),
            Err(RenderError::Node("device changed before assignment"))
        ));
        let old = root.path().join("old");
        fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
        let swapped = std::cell::Cell::new(false);
        assert!(render_access(&path, true, owner, |node| {
            if !swapped.replace(true) {
                fs::rename(&path, &old).unwrap();
                fs::write(&path, []).unwrap();
                fs::set_permissions(&path, Permissions::from_mode(0o600)).unwrap();
            }
            same(node)
        })
        .is_err());
        verify_owner_mode(&old, owner, 0o660).unwrap();
        assert!(render_access(&path, true, owner, same).is_err());
        verify_owner_mode(&path, owner, 0o600).unwrap();
    }

    #[test]
    fn kvm_command_refuses_missing_invalid_and_extra_group_arguments() {
        for args in [
            &[][..],
            &["0"],
            &["983"],
            &["4294967295"],
            &["owner"],
            &["1000", "/dev/null"],
        ] {
            let argv = std::iter::once("assign-kvm")
                .chain(args.iter().copied())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            assert_eq!(kvm_gid(&argv), None, "{argv:?}");
        }
        assert_eq!(kvm_gid(&["assign-kvm".into(), "1000".into()]), Some(1000));
    }

    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Scratch {
        path: PathBuf,
    }

    impl Scratch {
        fn new() -> Self {
            let path = env::temp_dir().join(format!(
                "td-seatd-test-{}-{}",
                process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            fs::set_permissions(&path, Permissions::from_mode(0o755)).unwrap();
            Scratch { path }
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[test]
    fn only_the_selected_brightness_attribute_is_delegated() {
        let root = td_fs::TempDir::new("td-seat-backlight").unwrap();
        let devices = root.path().join("devices");
        let class = root.path().join("class");
        let device = devices.join("intel_backlight");
        fs::create_dir_all(&device).unwrap();
        fs::create_dir(&class).unwrap();
        unix_fs::symlink(&device, class.join("intel_backlight")).unwrap();
        for (name, value) in [
            ("brightness", "1"),
            ("max_brightness", "100"),
            ("type", "raw"),
        ] {
            fs::write(device.join(name), value).unwrap();
            fs::set_permissions(device.join(name), Permissions::from_mode(0o600)).unwrap();
        }
        let identity = fs::metadata(root.path()).unwrap();
        let account = Account {
            uid: identity.uid(),
            gid: identity.gid(),
        };
        let panel = td_backlight::discover_in(&class, &devices)
            .unwrap()
            .unwrap();
        assign_backlight(&panel, "assign", account).unwrap();
        assign_backlight(&panel, "probe", account).unwrap();
        assert_eq!(
            fs::metadata(device.join("brightness")).unwrap().mode() & 0o777,
            0o644
        );
        assert_eq!(
            fs::metadata(device.join("max_brightness")).unwrap().mode() & 0o777,
            0o600
        );
        assert_eq!(
            fs::metadata(device.join("type")).unwrap().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn access_evidence_checks_kernel_denial_without_requiring_live_assignment() {
        let source = include_str!("main.rs");
        let body = source
            .split("fn probe_access(")
            .nth(1)
            .unwrap()
            .split("fn run(")
            .next()
            .unwrap();
        assert!(body.contains("require_human_process(&status, assignment.seat)?"));
        assert!(body.contains("denied_device_read(Path::new(FRAMEBUFFER))?"));
        assert!(body.contains(
            "for card in card_nodes(Path::new(DRI_DIR))? {\n        denied_device_read(&card)?;\n    }"
        ));
        assert!(body.contains(
            "for render in render_nodes(Path::new(DRI_DIR))? {\n        denied_device_read(&render)?;\n    }"
        ));
        assert!(body.contains("input_paths(Path::new(INPUT_DIR))?"));
        assert!(body.contains("denied_device_read(&path)?"));
        assert!(!body.contains("probe("));
        assert!(!body.contains("verify_owner_mode"));
    }

    fn drm_fixture(cards: &[&str], connected: &[&str]) -> td_fs::TempDir {
        let root = td_fs::TempDir::new("td-seatd-cards").unwrap();
        let dri = root.path().join("dri");
        let class = root.path().join("class");
        fs::create_dir_all(&dri).unwrap();
        fs::create_dir_all(&class).unwrap();
        fs::write(dri.join("renderD128"), b"").unwrap();
        for card in cards {
            fs::write(dri.join(card), b"").unwrap();
            let output = class.join(format!("{card}-eDP-1"));
            fs::create_dir_all(&output).unwrap();
            let status = if connected.contains(card) {
                "connected\n"
            } else {
                "disconnected\n"
            };
            fs::write(output.join("status"), status).unwrap();
        }
        root
    }

    /// Lay out `card`'s device as the kernel links it: the class entry's
    /// `device` resolving to `devices/<device>`, and, when given, that
    /// device's `driver` resolving to `bus/<bus>/drivers/<driver>`.
    fn card_device(root: &td_fs::TempDir, card: &str, device: &str, driver: Option<&str>) {
        let devices = root.path().join("devices").join(device);
        fs::create_dir_all(&devices).unwrap();
        let entry = root.path().join("class").join(card);
        fs::create_dir_all(&entry).unwrap();
        unix_fs::symlink(&devices, entry.join("device")).unwrap();
        if let Some(driver) = driver {
            let drivers = root.path().join("bus/any/drivers").join(driver);
            fs::create_dir_all(&drivers).unwrap();
            unix_fs::symlink(&drivers, devices.join("driver")).unwrap();
        }
    }

    fn selected(root: &td_fs::TempDir) -> Option<String> {
        select_card(&root.path().join("dri"), &root.path().join("class"))
            .unwrap()
            .map(|card| card.file_name().unwrap().to_string_lossy().into_owned())
    }

    #[test]
    fn the_card_with_a_display_is_the_one_driven() {
        let hybrid = drm_fixture(&["card0", "card1"], &["card1"]);
        assert_eq!(selected(&hybrid).as_deref(), Some("card1"));
        let both = drm_fixture(&["card0", "card1"], &["card0", "card1"]);
        assert_eq!(selected(&both).as_deref(), Some("card0"));
        // Number order, not name order: card10 sorts before card2 by name.
        let ordered = drm_fixture(&["card10", "card2"], &["card10", "card2"]);
        assert_eq!(selected(&ordered).as_deref(), Some("card2"));
    }

    #[test]
    fn a_card_with_nothing_connected_is_still_a_card() {
        let dark = drm_fixture(&["card1", "card0"], &[]);
        assert_eq!(selected(&dark).as_deref(), Some("card0"));
        let none = drm_fixture(&[], &[]);
        assert_eq!(selected(&none), None);
        let root = td_fs::TempDir::new("td-seatd-no-dri").unwrap();
        assert_eq!(
            select_card(&root.path().join("absent"), &root.path().join("absent")).unwrap(),
            None
        );
    }

    /// vgem drives no display and its nodes are the dmabuf boot check's, so
    /// it is never the driven card: not as card0 beside another, not with a
    /// connector reporting a display, and not as a machine's only card,
    /// which falls back to the framebuffer. It is known by its device's
    /// name or its driver's, never by its number.
    #[test]
    fn vgem_is_never_the_driven_card() {
        // vgem took card0 ahead of simpledrm's card1, by its faux device.
        let first = drm_fixture(&["card0", "card1"], &[]);
        card_device(&first, "card0", "faux/vgem", Some("faux_driver"));
        card_device(
            &first,
            "card1",
            "platform/simple-framebuffer.0",
            Some("simple-framebuffer"),
        );
        assert_eq!(selected(&first).as_deref(), Some("card1"));
        // A connector claiming a display does not make vgem drivable.
        let connected = drm_fixture(&["card0", "card1"], &["card0"]);
        card_device(&connected, "card0", "faux/vgem", None);
        assert_eq!(selected(&connected).as_deref(), Some("card1"));
        // By the driver's name, whatever the device is called.
        let platform = drm_fixture(&["card0", "card2"], &[]);
        card_device(&platform, "card0", "platform/vgem.0", Some("vgem"));
        assert_eq!(selected(&platform).as_deref(), Some("card2"));
        // Alone, vgem leaves no card: the compositor takes the framebuffer.
        let alone = drm_fixture(&["card0"], &["card0"]);
        card_device(&alone, "card0", "faux/vgem", Some("faux_driver"));
        assert_eq!(selected(&alone), None);
        // A card whose name merely contains vgem is still a card.
        let other = drm_fixture(&["card0"], &[]);
        card_device(&other, "card0", "pci0000:00/vgem-like", Some("virtio-pci"));
        assert_eq!(selected(&other).as_deref(), Some("card0"));
    }

    /// A card whose identity cannot be read is not taken for a drivable
    /// one: selection fails rather than guess. A class entry that is a file
    /// makes its `device` link unreadable (ENOTDIR) whoever runs the test;
    /// a missing entry or link is no vgem, as on a card without a device.
    #[test]
    fn an_unreadable_card_identity_fails_selection() {
        let root = drm_fixture(&["card0", "card1"], &["card1"]);
        fs::write(root.path().join("class/card0"), b"").unwrap();
        let class = root.path().join("class");
        assert!(select_card(&root.path().join("dri"), &class).is_err());
        assert!(is_vgem(&class, "card0").is_err());
        assert_eq!(is_vgem(&class, "card7"), Ok(false));
        // A device link that is a directory, not a link, is unreadable too.
        let dir = drm_fixture(&["card0"], &[]);
        fs::create_dir_all(dir.path().join("class/card0/device")).unwrap();
        assert!(select_card(&dir.path().join("dri"), &dir.path().join("class")).is_err());
    }

    #[test]
    fn render_nodes_are_listed_by_number_without_assuming_one() {
        let root = drm_fixture(&["card0"], &[]);
        let dri = root.path().join("dri");
        for name in [
            "renderD129",
            "renderD200",
            "renderD",
            "renderD0128",
            "render128",
        ] {
            fs::write(dri.join(name), b"").unwrap();
        }
        let names: Vec<String> = render_nodes(&dri)
            .unwrap()
            .iter()
            .map(|node| node.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["renderD128", "renderD129", "renderD200"]);
    }

    /// The grant follows the selection, so vgem's card stays as the kernel
    /// made it while the card beside it is assigned. Display assignment
    /// skips all render nodes. Each node starts 0644 here, a mode the
    /// assignment never leaves, so an untouched node is one still 0644.
    #[test]
    fn vgems_nodes_are_granted_to_no_one() {
        let root = drm_fixture(&["card0", "card1"], &[]);
        card_device(&root, "card0", "faux/vgem", Some("faux_driver"));
        let dri = root.path().join("dri");
        for node in ["card0", "card1", "renderD128", "renderD129"] {
            fs::write(dri.join(node), b"").unwrap();
            fs::set_permissions(dri.join(node), Permissions::from_mode(0o644)).unwrap();
        }
        let card = select_card(&dri, &root.path().join("class"))
            .unwrap()
            .unwrap();
        assert_eq!(card, dri.join("card1"));
        let dev = root.path().join("dev");
        let input = dev.join("input");
        let sound = dev.join("snd");
        let run = root.path().join("run");
        fs::create_dir_all(&input).unwrap();
        fs::create_dir_all(&sound).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::set_permissions(&run, Permissions::from_mode(0o755)).unwrap();
        fs::write(dev.join("fb0"), b"").unwrap();
        fs::write(input.join("event0"), b"").unwrap();
        fs::write(sound.join("pcmC0D0p"), b"").unwrap();
        let account = own_account(root.path());
        let assignment = Assignment {
            seat: account,
            compositor: account,
            audio: account,
        };
        let counts = assign(
            Display {
                framebuffer: &dev.join("fb0"),
                card: &card,
            },
            &input,
            &sound,
            &run.join("user/1000"),
            &run.join("td-audio"),
            assignment,
            false,
        )
        .unwrap();
        assert!(counts.card);
        assert_eq!(
            fs::metadata(dri.join("card1")).unwrap().mode() & 0o777,
            0o600
        );
        for untouched in ["card0", "renderD128", "renderD129"] {
            assert_eq!(
                fs::metadata(dri.join(untouched)).unwrap().mode() & 0o777,
                0o644,
                "{untouched}"
            );
        }
    }

    #[test]
    fn a_connector_of_another_card_says_nothing_of_this_one() {
        // card1's connector is not card10's.
        let root = drm_fixture(&["card1", "card10"], &["card10"]);
        assert_eq!(selected(&root).as_deref(), Some("card10"));
    }

    #[test]
    fn the_link_follows_the_selection_and_is_absent_without_a_card() {
        let root = td_fs::TempDir::new("td-seatd-link").unwrap();
        let link = root.path().join("card");
        let (one, two) = (Path::new("/dev/dri/card1"), Path::new("/dev/dri/card0"));
        publish_card(&link, None).unwrap();
        assert_eq!(published_card(&link).unwrap(), None);
        publish_card(&link, Some(one)).unwrap();
        assert_eq!(published_card(&link).unwrap().as_deref(), Some(one));
        publish_card(&link, Some(two)).unwrap();
        assert_eq!(published_card(&link).unwrap().as_deref(), Some(two));
        assert!(fs::symlink_metadata(link.with_extension("new")).is_err());
        publish_card(&link, None).unwrap();
        assert_eq!(published_card(&link).unwrap(), None);
    }

    #[test]
    fn only_a_cards_own_name_is_a_card() {
        let root = drm_fixture(&["card0", "card1"], &[]);
        for other in ["card+1", "card007", "card", "card1-eDP-1", "cardx"] {
            fs::write(root.path().join("dri").join(other), b"").unwrap();
        }
        let names: Vec<String> = card_nodes(&root.path().join("dri"))
            .unwrap()
            .iter()
            .map(|card| card.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, ["card0", "card1"]);
    }

    fn own_account(path: &Path) -> Account {
        let metadata = fs::metadata(path).unwrap();
        Account {
            uid: metadata.uid(),
            gid: metadata.gid(),
        }
    }

    #[test]
    fn watch_assigns_late_and_recreated_nodes_and_leaves_assigned_ones() {
        let root = td_fs::TempDir::new("td-seat-watch").unwrap();
        let input = root.path().join("input");
        fs::create_dir(&input).unwrap();
        let account = own_account(root.path());
        let mut watch = NodeWatch::default();
        let none = (Vec::new(), Vec::new());
        // A node present at boot, already assigned, is left alone.
        fs::write(input.join("event0"), b"").unwrap();
        assign_node(&input.join("event0"), INPUT_NODES, account, false).unwrap();
        assert_eq!(watch.tick(&input, INPUT_NODES, account, false), none);
        // A late node, root's mode 0600 being the kernel's, is assigned
        // and said once; `mouse0` and other names are never touched.
        fs::write(input.join("event5"), b"").unwrap();
        fs::set_permissions(input.join("event5"), Permissions::from_mode(0o644)).unwrap();
        fs::write(input.join("mouse0"), b"").unwrap();
        fs::set_permissions(input.join("mouse0"), Permissions::from_mode(0o644)).unwrap();
        let (assigned, said) = watch.tick(&input, INPUT_NODES, account, false);
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(assigned.len(), 1);
        assert!(assigned[0].starts_with(&format!(
            "assigned {}, device 0:0, inode ",
            input.join("event5").display()
        )));
        verify_owner_mode(&input.join("event5"), account, 0o600).unwrap();
        assert_eq!(watch.tick(&input, INPUT_NODES, account, false), none);
        assert_eq!(
            fs::metadata(input.join("mouse0")).unwrap().mode() & 0o777,
            0o644
        );
        // Loosened again by its owner, it is put back without a second line.
        fs::set_permissions(input.join("event5"), Permissions::from_mode(0o644)).unwrap();
        assert_eq!(watch.tick(&input, INPUT_NODES, account, false), none);
        verify_owner_mode(&input.join("event5"), account, 0o600).unwrap();
        // Recreated under the same name, it is a new node, assigned again.
        fs::remove_file(input.join("event5")).unwrap();
        fs::write(input.join("event5"), b"").unwrap();
        fs::set_permissions(input.join("event5"), Permissions::from_mode(0o640)).unwrap();
        let (assigned, said) = watch.tick(&input, INPUT_NODES, account, false);
        assert_eq!((assigned.len(), said.len()), (1, 0));
        verify_owner_mode(&input.join("event5"), account, 0o600).unwrap();
    }

    #[test]
    fn a_watch_failure_is_said_once_per_inode_and_does_not_end_it() {
        let root = td_fs::TempDir::new("td-seat-watch").unwrap();
        let input = root.path().join("input");
        fs::create_dir(&input).unwrap();
        let account = own_account(root.path());
        let mut watch = NodeWatch::default();
        let none = (Vec::new(), Vec::new());
        // A symlink is refused, never followed.
        fs::write(root.path().join("target"), b"").unwrap();
        fs::set_permissions(root.path().join("target"), Permissions::from_mode(0o644)).unwrap();
        unix_fs::symlink(root.path().join("target"), input.join("event3")).unwrap();
        fs::write(input.join("event4"), b"").unwrap();
        fs::set_permissions(input.join("event4"), Permissions::from_mode(0o644)).unwrap();
        let (assigned, said) = watch.tick(&input, INPUT_NODES, account, false);
        assert_eq!(assigned.len(), 1);
        assert_eq!(said.len(), 1);
        assert!(said[0].contains("refusing symlink"), "{said:?}");
        assert_eq!(
            fs::metadata(root.path().join("target")).unwrap().mode() & 0o777,
            0o644
        );
        // Retried each tick, said once.
        assert_eq!(watch.tick(&input, INPUT_NODES, account, false), none);
        // Once the node is gone the record is pruned, so a new failure at
        // the same name is said again.
        fs::remove_file(input.join("event3")).unwrap();
        assert_eq!(watch.tick(&input, INPUT_NODES, account, false), none);
        assert!(watch.reported.is_empty());
        fs::create_dir(input.join("event3")).unwrap();
        assert_eq!(watch.tick(&input, INPUT_NODES, account, false).1.len(), 1);
        // A failed directory read is said once per transition.
        let missing = root.path().join("missing");
        assert_eq!(watch.tick(&missing, INPUT_NODES, account, false).1.len(), 1);
        assert!(watch
            .tick(&missing, INPUT_NODES, account, false)
            .1
            .is_empty());
        watch.tick(&input, INPUT_NODES, account, false);
        assert_eq!(watch.tick(&missing, INPUT_NODES, account, false).1.len(), 1);
        // An overflow is its own transition, before and after a failed read.
        let crowded = root.path().join("crowded");
        fs::create_dir(&crowded).unwrap();
        for index in 0..=INPUT_DIRECTORY_ENTRIES {
            fs::write(crowded.join(format!("other{index}")), b"").unwrap();
        }
        let said = watch.tick(&crowded, INPUT_NODES, account, false).1;
        assert!(said[0].contains("more than 2048 entries"), "{said:?}");
        assert!(watch
            .tick(&crowded, INPUT_NODES, account, false)
            .1
            .is_empty());
        assert_eq!(watch.tick(&missing, INPUT_NODES, account, false).1.len(), 1);
        assert_eq!(watch.tick(&crowded, INPUT_NODES, account, false).1.len(), 1);
        // A node that is gone, or assigned after all, by the time its
        // assignment fails is not a failure.
        assert!(settled(&input.join("event9"), INPUT_NODES, account, false));
        assert!(settled(&input.join("event4"), INPUT_NODES, account, false));
        assert!(!settled(&input.join("event3"), INPUT_NODES, account, false));
    }

    #[test]
    fn watch_assigns_late_playback_nodes_to_audio_and_nothing_else() {
        let root = td_fs::TempDir::new("td-seat-watch-snd").unwrap();
        let snd = root.path().join("snd");
        let account = own_account(root.path());
        let mut watch = NodeWatch::default();
        let none = (Vec::new(), Vec::new());
        let loose = |path: &Path| {
            fs::write(path, b"").unwrap();
            fs::set_permissions(path, Permissions::from_mode(0o644)).unwrap();
        };
        // No sound card yet, so no `/dev/snd`: nothing to say.
        assert_eq!(watch.tick(&snd, PLAYBACK_NODES, account, false), none);
        // A card plugged in: its playback node is assigned and said once;
        // capture, control and timer nodes stay as the kernel made them.
        fs::create_dir(&snd).unwrap();
        for name in ["pcmC1D0p", "pcmC1D0c", "controlC1", "timer"] {
            loose(&snd.join(name));
        }
        let (assigned, said) = watch.tick(&snd, PLAYBACK_NODES, account, false);
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(assigned.len(), 1, "{assigned:?}");
        assert!(assigned[0].starts_with(&format!(
            "assigned {}, device 0:0, inode ",
            snd.join("pcmC1D0p").display()
        )));
        verify_owner_mode(&snd.join("pcmC1D0p"), account, 0o600).unwrap();
        for name in ["pcmC1D0c", "controlC1", "timer"] {
            let mode = fs::metadata(snd.join(name)).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o644, "{name}");
        }
        assert_eq!(watch.tick(&snd, PLAYBACK_NODES, account, false), none);
        // A refused node is said once, as for input.
        let refused = |snd: &Path| {
            unix_fs::symlink(root.path().join("target"), snd.join("pcmC3D0p")).unwrap();
        };
        refused(&snd);
        let said = watch.tick(&snd, PLAYBACK_NODES, account, false).1;
        assert!(
            said.len() == 1 && said[0].contains("refusing symlink"),
            "{said:?}"
        );
        assert_eq!(watch.tick(&snd, PLAYBACK_NODES, account, false), none);
        // Over the 1024-entry cap, the cut listing is said once.
        let crowded = root.path().join("crowded");
        fs::create_dir(&crowded).unwrap();
        for index in 0..=SOUND_DIRECTORY_ENTRIES {
            fs::write(crowded.join(format!("other{index}")), b"").unwrap();
        }
        let said = watch.tick(&crowded, PLAYBACK_NODES, account, false).1;
        assert!(
            said.len() == 1 && said[0].contains("more than 1024 entries"),
            "{said:?}"
        );
        assert!(watch
            .tick(&crowded, PLAYBACK_NODES, account, false)
            .1
            .is_empty());
        // Unplugging the last card takes `/dev/snd` with it, a complete
        // listing of nothing that forgets every record and the cut; plugged
        // in again, its nodes are new and the refusal and cut are said again.
        fs::remove_dir_all(&snd).unwrap();
        assert_eq!(watch.tick(&snd, PLAYBACK_NODES, account, false), none);
        assert!(watch.assigned.is_empty() && watch.reported.is_empty());
        assert_eq!(watch.listing, Listing::Read);
        assert_eq!(
            watch.tick(&crowded, PLAYBACK_NODES, account, false).1.len(),
            1
        );
        fs::create_dir(&snd).unwrap();
        loose(&snd.join("pcmC1D0p"));
        refused(&snd);
        let (assigned, said) = watch.tick(&snd, PLAYBACK_NODES, account, false);
        assert_eq!((assigned.len(), said.len()), (1, 1), "{said:?}");
        fs::remove_file(snd.join("pcmC3D0p")).unwrap();
        // Past the boot scan's 64 playback nodes, the first 64 in read
        // order are handled and the cap is said once. Every one starts
        // loose, so which one is left does not depend on read order.
        fs::set_permissions(snd.join("pcmC1D0p"), Permissions::from_mode(0o644)).unwrap();
        for device in 1..=MAX_PLAYBACK_DEVICES {
            loose(&snd.join(format!("pcmC2D{device}p")));
        }
        let said = watch.tick(&snd, PLAYBACK_NODES, account, false).1;
        assert_eq!(said.len(), 1, "{said:?}");
        assert!(
            said[0].contains("more than 64 playback devices"),
            "{said:?}"
        );
        let assigned = fs::read_dir(&snd)
            .unwrap()
            .filter(|entry| {
                let mode = entry.as_ref().unwrap().metadata().unwrap().mode();
                mode & 0o777 == 0o600
            })
            .count();
        assert_eq!(assigned, MAX_PLAYBACK_DEVICES);
        let loose_left = fs::read_dir(&snd)
            .unwrap()
            .filter(|entry| {
                let mode = entry.as_ref().unwrap().metadata().unwrap().mode();
                mode & 0o777 == 0o644
            })
            .count();
        assert_eq!(loose_left, 1);
        assert_eq!(watch.tick(&snd, PLAYBACK_NODES, account, false), none);
    }

    #[test]
    fn only_the_regular_file_seam_skips_the_input_major_check() {
        // A character device of another major, `/dev/null`'s 1, is refused
        // by the check that precedes any change.
        let null = Path::new("/dev/null");
        let refused = class_node(null, INPUT_NODES, true).unwrap_err();
        assert!(
            refused.contains("major 1, not an input device"),
            "{refused}"
        );
        assert!(!assigned_node(
            &fs::symlink_metadata(null).unwrap(),
            INPUT_NODES,
            own_account(Path::new("/")),
            true
        ));
        // A playback node is held to ALSA's major, at boot as in the watch.
        let refused = class_node(null, PLAYBACK_NODES, true).unwrap_err();
        assert!(refused.contains("major 1, not a sound device"), "{refused}");
        // The kernel's numbers: `INPUT_MAJOR` and `CONFIG_SND_MAJOR`.
        assert_eq!((INPUT_NODES.major, PLAYBACK_NODES.major), (13, 116));
        assert_eq!(td_fs::device_numbers(0x0d40), (13, 64));
        assert_eq!(
            td_fs::device_numbers((0x0012_3000 << 32) | (0xabc << 8)).0,
            0x0012_3abc
        );
        assert_eq!(
            td_fs::device_numbers((0x0012_3000 << 32) | (0x0456_7000 << 12) | 0x89).1,
            0x0456_7089
        );
        let source = include_str!("main.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        assert_eq!(production.matches("assign_node(").count(), 6);
        assert!(production.contains("assign_node(&path, CAPTURE_NODES, account, require_char)"));
        assert!(production
            .contains("capture.tick(Path::new(SOUND_DIR), CAPTURE_NODES, assignment.audio, true)"));
        assert!(production.contains(
            "        assign_node(path, INPUT_NODES, assignment.compositor, require_char)?;\n"
        ));
        assert!(production
            .contains("        assign_node(path, PLAYBACK_NODES, account, require_char)?;\n"));
        assert!(production
            .contains("            match assign_node(&path, class, account, require_char) {\n"));
        assert!(production.contains(
            "            Path::new(INPUT_DIR),\n            INPUT_NODES,\n            assignment.compositor,\n"
        ));
        assert!(production.contains(
            "playback.tick(Path::new(SOUND_DIR), PLAYBACK_NODES, assignment.audio, true);\n"
        ));
        assert!(production.contains(
            "                match assign_node(path, CONTROL_NODES, account, require_char) {\n"
        ));
        assert!(production.contains(
            "control.tick(Path::new(SOUND_DIR), CONTROL_NODES, assignment.audio, true);\n"
        ));
        assert!(production.contains(
            "            .chain(failed)\n            .chain(cards)\n            .chain(refused)\n"
        ));
        // A control node is held to ALSA's major as a playback node is.
        assert_eq!(CONTROL_NODES.major, 116);
        let refused = class_node(null, CONTROL_NODES, true).unwrap_err();
        assert!(refused.contains("major 1, not a sound device"), "{refused}");
        // The check comes first in every assignment and in the probe.
        assert!(production.contains(
            "    let node = class_node(path, class, require_char)?;\n    assign_path(path, account, require_char)?;\n"
        ));
        assert!(production.contains("Err(_) if settled(&path, class, account, require_char) => {}"));
        assert!(production.contains(
            "    for path in &inputs {\n        class_node(path, INPUT_NODES, require_char)?;\n"
        ));
        assert!(production.contains(
            "    for path in &playback {\n        class_node(path, PLAYBACK_NODES, require_char)?;\n"
        ));
        assert!(production
            .contains("            class_node(path, CONTROL_NODES, require_char).is_ok()\n"));
    }

    #[test]
    fn event_names_are_narrow() {
        assert!(event_name("event0"));
        assert!(event_name("event123"));
        for bad in ["event", "event-1", "mouse0", "event0.bak"] {
            assert!(!event_name(bad), "{bad}");
        }
    }

    #[test]
    fn compositor_identity_is_canonical_dedicated_and_required() {
        for uid in [
            "0",
            "0993",
            "1000",
            "994",
            "983",
            "65536",
            "-1",
            "4294967296",
        ] {
            let arguments = [
                "--uid",
                "1000",
                "--gid",
                "1000",
                "--compositor-uid",
                uid,
                "--audio-uid",
                "994",
                "--audio-gid",
                "994",
            ]
            .map(str::to_string);
            assert!(parse_assignment(&arguments).is_err(), "{uid}");
        }
        let missing = [
            "--uid",
            "1000",
            "--gid",
            "1000",
            "--audio-uid",
            "994",
            "--audio-gid",
            "994",
        ]
        .map(str::to_string);
        assert!(parse_assignment(&missing).is_err());
    }

    #[test]
    fn device_denial_probe_requires_all_human_credentials_and_real_denial() {
        let account = Account {
            uid: 1000,
            gid: 1000,
        };
        let good = "Uid:\t1000\t1000\t1000\t1000\nGid:\t1000\t1000\t1000\t1000\n";
        assert!(require_human_process(good, account).is_ok());
        for column in 0..4 {
            for key in ["Uid:", "Gid:"] {
                let bad: String = good
                    .lines()
                    .map(|line| {
                        if line.starts_with(key) {
                            let mut fields = ["1000"; 4];
                            fields[column] = "0";
                            format!("{key}\t{}\n", fields.join("\t"))
                        } else {
                            format!("{line}\n")
                        }
                    })
                    .collect();
                assert!(require_human_process(&bad, account).is_err());
            }
        }
        let scratch = Scratch::new();
        let device = scratch.path.join("device");
        assert!(denied_device_read(&device).is_err());
        fs::write(&device, b"readable").unwrap();
        assert!(denied_device_read(&device).is_err());
        if fs::metadata(&device).unwrap().uid() != 0 {
            fs::set_permissions(&device, Permissions::from_mode(0o0)).unwrap();
            assert!(denied_device_read(&device).is_ok());
        }
    }

    #[test]
    fn playback_names_exclude_capture_and_control_devices() {
        assert!((CAPTURE_NODES.name)("pcmC12D34c"));
        for name in ["pcmC0D0p", "pcmCD0c", "controlC0", "pcmC0D0c.bak"] {
            assert!(!(CAPTURE_NODES.name)(name));
        }
        for good in ["pcmC0D0p", "pcmC12D34p"] {
            assert!(playback_name(good), "{good}");
        }
        for bad in [
            "pcmC0D0c",
            "pcmC0D0",
            "pcmCD0p",
            "pcmC0Dp",
            "pcmC0D0p.bak",
            "controlC0",
            "seq",
            "timer",
        ] {
            assert!(!playback_name(bad), "{bad}");
        }
    }

    #[test]
    fn control_names_are_each_cards_control_node_alone() {
        for good in ["controlC0", "controlC31"] {
            assert!(control_name(good), "{good}");
        }
        for bad in [
            "controlC",
            "controlCx",
            "controlC0.bak",
            "control0",
            "pcmC0D0p",
            "pcmC0D0c",
            "hwC0D0",
            "seq",
            "timer",
        ] {
            assert!(!control_name(bad), "{bad}");
        }
    }

    /// A card plugged in after the seat oneshot: its control node is given
    /// to audio by the watch, as its playback node is, and past ALSA's 32
    /// cards the cap is said.
    #[test]
    fn watch_assigns_late_control_nodes_to_audio() {
        let root = td_fs::TempDir::new("td-seat-watch-control").unwrap();
        let snd = root.path().join("snd");
        let account = own_account(root.path());
        let mut watch = NodeWatch::default();
        fs::create_dir(&snd).unwrap();
        for name in ["controlC1", "pcmC1D0p", "pcmC1D0c"] {
            fs::write(snd.join(name), b"").unwrap();
            fs::set_permissions(snd.join(name), Permissions::from_mode(0o644)).unwrap();
        }
        let (assigned, said) = watch.tick(&snd, CONTROL_NODES, account, false);
        assert!(said.is_empty(), "{said:?}");
        assert_eq!(assigned.len(), 1, "{assigned:?}");
        verify_owner_mode(&snd.join("controlC1"), account, 0o600).unwrap();
        for name in ["pcmC1D0p", "pcmC1D0c"] {
            let mode = fs::metadata(snd.join(name)).unwrap().mode() & 0o777;
            assert_eq!(mode, 0o644, "{name}");
        }
        for card in 2..=MAX_CONTROL_DEVICES + 1 {
            fs::write(snd.join(format!("controlC{card}")), b"").unwrap();
        }
        let said = watch.tick(&snd, CONTROL_NODES, account, false).1;
        assert!(
            said.len() == 1 && said[0].contains("more than 32 card control devices"),
            "{said:?}"
        );
        assert!(sound_paths(&snd, CONTROL_NODES).is_err());
    }

    /// A control node that will not be assigned costs the daemon its card's
    /// mixer, never the audio start: the playback nodes are still assigned
    /// and counted, and so is every other control node.
    #[test]
    fn a_refused_control_node_does_not_fail_the_audio_start() {
        let root = td_fs::TempDir::new("td-seat-control-refused").unwrap();
        let snd = root.path().join("snd");
        let account = own_account(root.path());
        fs::create_dir(&snd).unwrap();
        for name in ["pcmC0D0p", "controlC0"] {
            fs::write(snd.join(name), b"").unwrap();
        }
        unix_fs::symlink(root.path().join("target"), snd.join("controlC1")).unwrap();
        unix_fs::symlink(root.path().join("target"), snd.join("pcmC1D0c")).unwrap();
        assert_eq!(assign_audio(&snd, account, false, "test").unwrap(), (1, 1));
        verify_owner_mode(&snd.join("pcmC0D0p"), account, 0o600).unwrap();
        verify_owner_mode(&snd.join("controlC0"), account, 0o600).unwrap();
        // A refused playback node still fails it.
        unix_fs::symlink(root.path().join("target"), snd.join("pcmC1D0p")).unwrap();
        assert!(assign_audio(&snd, account, false, "test").is_err());
    }

    #[test]
    fn playback_scan_accepts_no_sound_hardware_and_caps_named_devices() {
        let scratch = Scratch::new();
        let absent = scratch.path.join("absent");
        assert!(sound_paths(&absent, PLAYBACK_NODES).unwrap().is_empty());

        let sound = scratch.path.join("snd");
        fs::create_dir(&sound).unwrap();
        for device in 0..MAX_PLAYBACK_DEVICES {
            fs::write(sound.join(format!("pcmC0D{device}p")), b"").unwrap();
        }
        assert_eq!(
            sound_paths(&sound, PLAYBACK_NODES).unwrap().len(),
            MAX_PLAYBACK_DEVICES
        );
        fs::write(sound.join(format!("pcmC0D{MAX_PLAYBACK_DEVICES}p")), b"").unwrap();
        assert!(sound_paths(&sound, PLAYBACK_NODES).is_err());
    }

    #[test]
    fn account_parser_rejects_root_duplicates_and_shared_identities() {
        let assignment = |uid: &str, gid: &str, audio_uid: &str, audio_gid: &str| {
            parse_assignment(&[
                "--uid".into(),
                uid.into(),
                "--gid".into(),
                gid.into(),
                "--compositor-uid".into(),
                "993".into(),
                "--audio-uid".into(),
                audio_uid.into(),
                "--audio-gid".into(),
                audio_gid.into(),
            ])
        };
        assert!(assignment("1000", "1000", "994", "994").is_ok());
        assert!(parse_assignment(&[
            "--uid".into(),
            "1000".into(),
            "--gid".into(),
            "1000".into(),
            "--audio-gid".into(),
            "994".into(),
        ])
        .is_err());
        assert!(parse_assignment(&[
            "--uid".into(),
            "1000".into(),
            "--gid".into(),
            "1000".into(),
            "--audio-uid".into(),
            "994".into(),
        ])
        .is_err());
        for (uid, gid, audio_uid, audio_gid) in [
            ("0", "1000", "994", "994"),
            ("1000", "0", "994", "994"),
            ("1000", "1000", "0", "994"),
            ("1000", "1000", "994", "0"),
            ("1000", "1000", "1000", "994"),
            ("1000", "1000", "994", "1000"),
            ("1000", "983", "994", "994"),
            ("1000", "1000", "994", "983"),
        ] {
            assert!(assignment(uid, gid, audio_uid, audio_gid).is_err());
        }
        assert!(parse_assignment(&[
            "--uid".into(),
            "1000".into(),
            "--uid".into(),
            "1001".into(),
            "--gid".into(),
            "1000".into(),
            "--audio-uid".into(),
            "994".into(),
            "--audio-gid".into(),
            "994".into(),
        ])
        .is_err());
    }

    #[test]
    fn audio_exec_parser_preserves_the_literal_service_command() {
        let args = [
            "--uid",
            "1000",
            "--gid",
            "1000",
            "--compositor-uid",
            "993",
            "--audio-uid",
            "994",
            "--audio-gid",
            "994",
            "--",
            "/bin/td-login",
            "exec-service-as",
            "audio",
            "--",
            "/bin/td-audio",
            "serve",
        ]
        .map(String::from);
        let parsed = parse_audio_exec(&args).unwrap();
        assert_eq!(parsed.assignment.seat.uid, 1000);
        assert_eq!(parsed.assignment.seat.gid, 1000);
        assert_eq!(parsed.assignment.audio.uid, 994);
        assert_eq!(parsed.assignment.audio.gid, 994);
        assert_eq!(parsed.program, "/bin/td-login");
        assert_eq!(
            parsed.arguments,
            ["exec-service-as", "audio", "--", "/bin/td-audio", "serve"]
        );

        let missing_separator = args[..10].to_vec();
        assert!(parse_audio_exec(&missing_separator).is_err());
        let missing_program = args[..11].to_vec();
        assert!(parse_audio_exec(&missing_program).is_err());
        for program in ["td-login", "/"] {
            let mut invalid = args[..11].to_vec();
            invalid.push(program.into());
            assert!(parse_audio_exec(&invalid).is_err(), "{program}");
        }
    }

    #[test]
    fn vm_port_scan_selects_only_the_td_name_and_refuses_duplicates() {
        let scratch = Scratch::new();
        let sys = scratch.path.join("ports");
        assert!(vm_port(&sys, Path::new("/dev")).unwrap().is_none());
        fs::create_dir_all(sys.join("vport0p1")).unwrap();
        fs::create_dir_all(sys.join("vport0p2")).unwrap();
        fs::write(sys.join("vport0p1/name"), b"com.other.port\n").unwrap();
        fs::write(sys.join("vport0p2/name"), b"org.td.vm.1\n").unwrap();
        assert_eq!(
            vm_port(&sys, Path::new("/dev")).unwrap(),
            Some(PathBuf::from("/dev/vport0p2"))
        );
        fs::write(sys.join("vport0p1/name"), b"org.td.vm.1\n").unwrap();
        assert!(vm_port(&sys, Path::new("/dev"))
            .unwrap_err()
            .contains("duplicate"));
        assert!(include_str!("../../td-compositor/src/vm_wire.rs").contains("\"org.td.vm.1\""));
    }

    #[test]
    fn vm_port_wait_observes_a_late_name_and_bounds_absence() {
        let scratch = Scratch::new();
        let sys = scratch.path.join("sys");
        fs::create_dir_all(sys.join("vport0p1")).unwrap();
        let name = sys.join("vport0p1/name");
        let publisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            fs::write(name, b"org.td.vm.1\n").unwrap();
        });
        assert_eq!(
            wait_vm_port(&sys, Path::new("/dev"), Duration::from_secs(2)).unwrap(),
            Some(PathBuf::from("/dev/vport0p1"))
        );
        publisher.join().unwrap();
        fs::remove_file(sys.join("vport0p1/name")).unwrap();
        assert_eq!(
            wait_vm_port(&sys, Path::new("/dev"), Duration::ZERO).unwrap(),
            None
        );
    }

    #[test]
    fn vm_port_assignment_clears_absence_and_refuses_renumber_before_mutation() {
        let scratch = Scratch::new();
        let meta = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let old = scratch.path.join("vport0p1");
        let new = scratch.path.join("vport0p2");
        fs::write(&old, b"").unwrap();
        fs::write(&new, b"").unwrap();
        fs::set_permissions(&new, Permissions::from_mode(0o644)).unwrap();
        assign_vm_port_path(&scratch.path, account, Some(&old), false).unwrap();
        assign_vm_port_path(&scratch.path, account, Some(&old), false).unwrap();
        assert_eq!(fs::metadata(&old).unwrap().mode() & 0o777, 0o600);
        assert!(
            assign_vm_port_path(&scratch.path, account, Some(&new), false)
                .unwrap_err()
                .contains("assignment changed")
        );
        assert_eq!(fs::metadata(&new).unwrap().mode() & 0o777, 0o644);
        assert_eq!(
            fs::read(scratch.path.join("vm-port")).unwrap(),
            old.as_os_str().as_encoded_bytes()
        );
        fs::remove_file(&old).unwrap();
        assign_vm_port_path(&scratch.path, account, None, false).unwrap();
        assert!(!scratch.path.join("vm-port").exists());
        assign_vm_port_path(&scratch.path, account, None, false).unwrap();
        assign_vm_port_path(&scratch.path, account, Some(&new), false).unwrap();
    }

    #[test]
    fn optional_vm_failure_clears_authority_but_cleanup_failure_refuses() {
        let scratch = Scratch::new();
        let meta = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let record = scratch.path.join("vm-port");
        fs::write(&record, b"stale").unwrap();
        optional_vm_assignment(&scratch.path, account, Err("duplicate ports".into())).unwrap();
        assert!(!record.exists());
        fs::create_dir(&record).unwrap();
        assert!(optional_vm_assignment(&scratch.path, account, Err("scan failed".into())).is_err());
    }

    #[test]
    fn vm_port_lookup_errors_refuse_before_delegation() {
        let scratch = Scratch::new();
        let meta = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: meta.uid(),
            gid: meta.gid(),
        };
        let runtime = scratch.path.join("not-a-directory");
        let device = scratch.path.join("vport0p1");
        fs::write(&runtime, b"").unwrap();
        fs::write(&device, b"").unwrap();
        fs::set_permissions(&device, Permissions::from_mode(0o644)).unwrap();
        assert!(assign_vm_port_path(&runtime, account, Some(&device), false).is_err());
        assert_eq!(fs::metadata(&device).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn assignment_is_bounded_to_framebuffer_events_and_runtime() {
        let scratch = Scratch::new();
        let dev = scratch.path.join("dev");
        let input = dev.join("input");
        let run = scratch.path.join("run");
        let sound = dev.join("snd");
        let runtime = run.join("user/1000");
        let audio_runtime = run.join("td-audio");
        fs::create_dir_all(&input).unwrap();
        fs::create_dir(&sound).unwrap();
        fs::create_dir(&run).unwrap();
        fs::set_permissions(&run, Permissions::from_mode(0o755)).unwrap();
        fs::write(dev.join("fb0"), b"").unwrap();
        fs::create_dir(dev.join("dri")).unwrap();
        fs::write(dev.join("dri/card0"), b"").unwrap();
        fs::set_permissions(dev.join("dri/card0"), Permissions::from_mode(0o644)).unwrap();
        fs::write(dev.join("dri/renderD128"), b"render").unwrap();
        fs::set_permissions(dev.join("dri/renderD128"), Permissions::from_mode(0o644)).unwrap();
        fs::write(input.join("event0"), b"").unwrap();
        fs::write(input.join("event12"), b"").unwrap();
        fs::write(input.join("mouse0"), b"untouched").unwrap();
        fs::write(sound.join("pcmC0D0p"), b"").unwrap();
        fs::write(sound.join("pcmC0D0c"), b"capture").unwrap();
        fs::write(sound.join("controlC0"), b"control").unwrap();
        let metadata = fs::metadata(&scratch.path).unwrap();
        let assignment = Assignment {
            seat: Account {
                uid: metadata.uid(),
                gid: metadata.gid(),
            },
            compositor: Account {
                uid: metadata.uid(),
                gid: metadata.gid(),
            },
            audio: Account {
                uid: metadata.uid(),
                gid: metadata.gid(),
            },
        };
        let count = assign(
            Display {
                framebuffer: &dev.join("fb0"),
                card: &dev.join("dri/card0"),
            },
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false,
        )
        .unwrap();
        assert_eq!(
            count,
            Counts {
                card: true,
                inputs: 2,
                playback: 1,
                controls: 1,
            }
        );
        assert_eq!(
            fs::read(input.join("mouse0")).unwrap(),
            b"untouched".to_vec()
        );
        assert_eq!(fs::read(sound.join("pcmC0D0c")).unwrap(), b"capture");
        verify_owner_mode(&sound.join("pcmC0D0c"), assignment.audio, 0o600).unwrap();
        assert_eq!(fs::read(sound.join("controlC0")).unwrap(), b"control");
        verify_owner_mode(&sound.join("controlC0"), assignment.audio, 0o600).unwrap();
        verify_owner_mode(&dev.join("dri/card0"), assignment.compositor, 0o600).unwrap();
        // Render access is separate from display assignment.
        assert_eq!(
            fs::metadata(dev.join("dri/renderD128")).unwrap().mode() & 0o777,
            0o644
        );
        assert_eq!(
            probe(
                Display {
                    framebuffer: &dev.join("fb0"),
                    card: &dev.join("dri/card0")
                },
                &input,
                &sound,
                &runtime,
                &audio_runtime,
                assignment,
                false,
            )
            .unwrap(),
            Counts {
                card: true,
                inputs: 2,
                playback: 1,
                controls: 1,
            }
        );
        assert_eq!(
            fs::symlink_metadata(&audio_runtime)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o755
        );
        let vm_runtime = shared_runtime(&runtime, "td-guest").unwrap();
        verify_owner_mode(&vm_runtime, assignment.seat, 0o755).unwrap();
        verify_runtime_base(vm_runtime.parent().unwrap(), false).unwrap();
        fs::set_permissions(&vm_runtime, Permissions::from_mode(0o777)).unwrap();
        assert!(probe(
            Display {
                framebuffer: &dev.join("fb0"),
                card: &dev.join("dri/card0")
            },
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false
        )
        .is_err());
        let base = fs::symlink_metadata(run.join("user")).unwrap();
        assert!(base.file_type().is_dir());
        assert_eq!(base.permissions().mode() & 0o7777, 0o755);
    }

    #[test]
    fn a_machine_without_a_card_is_assigned_and_probed_without_one() {
        let scratch = Scratch::new();
        let dev = scratch.path.join("dev");
        let input = dev.join("input");
        let run = scratch.path.join("run");
        let sound = dev.join("snd");
        let runtime = run.join("user/1000");
        let audio_runtime = run.join("td-audio");
        fs::create_dir_all(&input).unwrap();
        fs::create_dir(&sound).unwrap();
        fs::create_dir(&run).unwrap();
        fs::set_permissions(&run, Permissions::from_mode(0o755)).unwrap();
        fs::write(dev.join("fb0"), b"").unwrap();
        fs::write(input.join("event0"), b"").unwrap();
        let metadata = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };
        let assignment = Assignment {
            seat: account,
            compositor: account,
            audio: account,
        };
        let card = dev.join("dri/card0");
        let expected = Counts {
            card: false,
            inputs: 1,
            playback: 0,
            controls: 0,
        };
        let assigned = assign(
            Display {
                framebuffer: &dev.join("fb0"),
                card: &card,
            },
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false,
        );
        assert_eq!(assigned.unwrap(), expected);
        let probed = probe(
            Display {
                framebuffer: &dev.join("fb0"),
                card: &card,
            },
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false,
        );
        assert_eq!(probed.unwrap(), expected);
        // A card that appears later is not silently taken as assigned.
        fs::create_dir(dev.join("dri")).unwrap();
        fs::write(&card, b"").unwrap();
        fs::set_permissions(&card, Permissions::from_mode(0o644)).unwrap();
        assert!(probe(
            Display {
                framebuffer: &dev.join("fb0"),
                card: &card
            },
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false
        )
        .unwrap_err()
        .contains("expected 0600"));
    }

    #[test]
    fn a_card_that_is_a_symlink_is_refused_not_followed() {
        let scratch = Scratch::new();
        let dev = scratch.path.join("dev");
        let input = dev.join("input");
        let run = scratch.path.join("run");
        let sound = dev.join("snd");
        let runtime = run.join("user/1000");
        let audio_runtime = run.join("td-audio");
        fs::create_dir_all(&input).unwrap();
        fs::create_dir(&sound).unwrap();
        fs::create_dir(&run).unwrap();
        fs::set_permissions(&run, Permissions::from_mode(0o755)).unwrap();
        fs::write(dev.join("fb0"), b"").unwrap();
        fs::write(input.join("event0"), b"").unwrap();
        let target = scratch.path.join("target");
        fs::write(&target, b"").unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o644)).unwrap();
        fs::create_dir(dev.join("dri")).unwrap();
        let card = dev.join("dri/card0");
        unix_fs::symlink(&target, &card).unwrap();
        let metadata = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };
        let assignment = Assignment {
            seat: account,
            compositor: account,
            audio: account,
        };
        let display = Display {
            framebuffer: &dev.join("fb0"),
            card: &card,
        };
        let assigned = assign(
            display,
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false,
        );
        assert!(assigned.unwrap_err().contains("refusing symlink"));
        let probed = probe(
            display,
            &input,
            &sound,
            &runtime,
            &audio_runtime,
            assignment,
            false,
        );
        assert!(probed.unwrap_err().contains("refusing symlink"));
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o777, 0o644);
    }

    #[test]
    fn audio_runtime_refuses_a_symlink_without_touching_its_target() {
        let scratch = Scratch::new();
        let runtime = scratch.path.join("td-audio");
        let target = scratch.path.join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o700)).unwrap();
        unix_fs::symlink(&target, &runtime).unwrap();
        let metadata = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };

        let error = prepare_audio_runtime(&runtime, account, false).unwrap_err();
        assert!(error.contains("exists but is not a directory"));
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o7777,
            0o700
        );
    }

    #[test]
    fn compositor_runtime_is_separate_and_refuses_redirected_parents() {
        let scratch = Scratch::new();
        let run = scratch.path.join("run");
        fs::create_dir(&run).unwrap();
        fs::set_permissions(&run, Permissions::from_mode(0o755)).unwrap();
        let metadata = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };
        let path = compositor_runtime(&run.join("user/1000")).unwrap();
        assert_eq!(path, run.join("td-compositor/1000"));
        prepare_compositor_runtime(&path, account, false).unwrap();
        verify_owner_mode(&path, account, 0o755).unwrap();
        fs::remove_dir(&path).unwrap();
        fs::remove_dir(run.join("td-compositor")).unwrap();
        let target = scratch.path.join("target");
        fs::create_dir(&target).unwrap();
        fs::set_permissions(&target, Permissions::from_mode(0o700)).unwrap();
        unix_fs::symlink(&target, run.join("td-compositor")).unwrap();
        assert!(prepare_compositor_runtime(&path, account, false).is_err());
        assert!(!target.join("1000").exists());
        assert_eq!(fs::metadata(&target).unwrap().mode() & 0o7777, 0o700);
    }

    #[test]
    fn audio_runtime_does_not_repair_its_parent() {
        let scratch = Scratch::new();
        fs::set_permissions(&scratch.path, Permissions::from_mode(0o700)).unwrap();
        let runtime = scratch.path.join("td-audio");
        let metadata = fs::metadata(&scratch.path).unwrap();
        let account = Account {
            uid: metadata.uid(),
            gid: metadata.gid(),
        };

        let error = prepare_audio_runtime(&runtime, account, false).unwrap_err();
        assert!(error.contains("expected 0755"));
        assert_eq!(
            fs::symlink_metadata(&scratch.path)
                .unwrap()
                .permissions()
                .mode()
                & 0o7777,
            0o700
        );
        assert!(!runtime.exists());
    }

    /// The audio state directory is made 0700 for the account, put back
    /// when loosened, and refused when the name is anything but a
    /// directory or its parent is not the expected 0755 one.
    #[test]
    fn the_audio_state_directory_is_the_accounts_alone() {
        let root = td_fs::TempDir::new("td-seat-audio-state").unwrap();
        let base = root.path().join("lib");
        fs::create_dir(&base).unwrap();
        fs::set_permissions(&base, Permissions::from_mode(0o755)).unwrap();
        let account = own_account(root.path());
        let state = base.join("td-audio");
        prepare_audio_state(&state, account, false).unwrap();
        verify_owner_mode(&state, account, 0o700).unwrap();
        fs::set_permissions(&state, Permissions::from_mode(0o755)).unwrap();
        fs::write(state.join("state"), b"kept").unwrap();
        prepare_audio_state(&state, account, false).unwrap();
        verify_owner_mode(&state, account, 0o700).unwrap();
        assert_eq!(fs::read(state.join("state")).unwrap(), b"kept");
        fs::remove_dir_all(&state).unwrap();
        unix_fs::symlink(root.path(), &state).unwrap();
        assert!(prepare_audio_state(&state, account, false).is_err());
        fs::remove_file(&state).unwrap();
        fs::write(&state, b"").unwrap();
        assert!(prepare_audio_state(&state, account, false).is_err());
        fs::remove_file(&state).unwrap();
        fs::set_permissions(&base, Permissions::from_mode(0o777)).unwrap();
        assert!(prepare_audio_state(&state, account, false).is_err());
        assert!(!state.exists(), "nothing is made under a loose parent");
        // As root, the parent must be root's too.
        fs::set_permissions(&base, Permissions::from_mode(0o755)).unwrap();
        let mine = fs::metadata(&base).unwrap().uid() != 0;
        assert_eq!(prepare_audio_state(&state, account, true).is_err(), mine);
        // `exec-audio` prepares it as root, after the sound nodes and
        // before the exec, and a failure is said, not fatal.
        let source = include_str!("main.rs");
        let production = source.split("#[cfg(test)]").next().unwrap();
        let exec = production.split("fn exec_audio(").nth(1).unwrap();
        let exec = exec.split("\n}\n").next().unwrap();
        let playback = exec.find("assign_audio(").unwrap();
        let voice = exec.find("if let Err(error) = prepare_audio_directory(Path::new(\"/run/td-voice\"), voice, 0o750, true)").unwrap();
        assert!(exec.contains("uid: options.assignment.audio.uid,"));
        assert!(exec.contains("gid: options.assignment.compositor.gid,"));
        let state = exec
            .find(
                "if let Err(error) = prepare_audio_state(Path::new(AUDIO_STATE), \
                 options.assignment.audio, true)",
            )
            .unwrap();
        let program = exec.find("Command::new(options.program)").unwrap();
        assert!(playback < voice && voice < state && state < program);
        assert_eq!(exec.matches("prepare_audio_state(").count(), 1);
    }

    /// A key gets the group when it is first plugged in and again under each
    /// new node; another device never does, also under a number a key had.
    #[test]
    fn the_watch_gives_each_plugged_key_to_the_browsers_and_no_other_device() {
        use std::cell::RefCell;
        #[derive(Clone, Copy)]
        struct Fake {
            inode: u64,
            fido: bool,
            granted: bool,
        }
        let nodes = RefCell::new([None::<Fake>; 256]);
        let tries = RefCell::new(0);
        let mut watch = KeyWatch([(0, 0); 256]);
        let mut tick = || {
            let mut said = Vec::new();
            watch.tick(
                |index| {
                    nodes.borrow()[usize::from(index)].map(|node| KeyNode {
                        inode: node.inode,
                        granted: node.granted,
                    })
                },
                |index| {
                    *tries.borrow_mut() += 1;
                    let mut nodes = nodes.borrow_mut();
                    let node = nodes[usize::from(index)].as_mut().unwrap();
                    node.granted = node.fido;
                    Ok(node.fido)
                },
                |line| said.push(line.to_string()),
            );
            said
        };
        let plug = |index: usize, inode, fido| {
            nodes.borrow_mut()[index] = Some(Fake {
                inode,
                fido,
                granted: false,
            });
        };
        assert!(tick().is_empty());
        plug(3, 10, true);
        assert_eq!(tick(), ["/dev/hidraw3 is a browser's key"]);
        assert!(tick().is_empty());
        // Unplugged and replaced between two ticks, then by a keyboard.
        plug(3, 11, true);
        plug(255, 12, true);
        assert_eq!(tick().len(), 2);
        plug(3, 13, false);
        *tries.borrow_mut() = 0;
        for _ in 0..3 * KEY_TRIES {
            assert!(tick().is_empty());
        }
        assert!(!nodes.borrow()[3].unwrap().granted);
        assert_eq!(*tries.borrow(), u32::from(KEY_TRIES));
        nodes.borrow_mut()[3] = None;
        tick();
        plug(3, 13, true);
        assert_eq!(tick().len(), 1);
    }

    #[test]
    fn a_key_that_cannot_be_granted_is_said_once() {
        let mut watch = KeyWatch([(0, 0); 256]);
        let mut said = Vec::new();
        for _ in 0..3 * KEY_TRIES {
            watch.tick(
                |index| {
                    (index == 1).then_some(KeyNode {
                        inode: 1,
                        granted: false,
                    })
                },
                |_| Err(io::ErrorKind::PermissionDenied.into()),
                |line| said.push(line.to_string()),
            );
        }
        assert_eq!(said, ["grant /dev/hidraw1: permission denied"]);
    }
}
