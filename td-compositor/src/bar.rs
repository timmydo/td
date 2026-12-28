use crate::allocation::{self, Alloc};
use crate::clock::Clock;
use crate::text::{Text, CELL_HEIGHT};
use crate::ui;
use crate::update_status::{Files, Update, Watch, Words};
use std::io::{self, Read, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Tall enough for one line of text cells with a little air. The tiling area
/// is the output minus this, so the number is layout, not decoration.
pub const BAR_HEIGHT: usize = 24;
/// The text cell centred down the band.
const TEXT_TOP: usize = (BAR_HEIGHT - CELL_HEIGHT) / 2;
const TEXT_LEFT: usize = 8;
pub(crate) const BACKGROUND: [u8; 4] = [0x18, 0x14, 0x20, 0];
pub(crate) const INK: [u8; 4] = [0xd0, 0xc8, 0xe0, 0];
/// Air either side of a workspace number inside its own cell. The cell is the
/// number and this twice, so a workspace costs the status line sixteen pixels
/// rather than a fixed column — which matters, since the two share one strip
/// and the clock is what gives way when they do not both fit.
const DESK_PAD: usize = 4;
/// Air either side of a pending launch's state inside its inverted cell.
const LAUNCH_PAD: usize = 6;
/// The launcher's button, the strip's FIRST cell: a press on it opens the
/// launcher, which is the pointer's `Super+Enter`. As wide as the band is
/// tall, so the mark sits in a square of its own and the workspaces start
/// after it rather than under it.
pub const LAUNCHER_WIDTH: usize = BAR_HEIGHT;
/// The button's mark: three bars, each `MARK_WIDTH` wide and `MARK_THICK`
/// tall, `MARK_STEP` apart and centred in the button. Drawn as fills rather
/// than a glyph, so it needs nothing from the font and lands on the same
/// pixels at every size of output.
const MARK_WIDTH: usize = 12;
const MARK_THICK: usize = 2;
const MARK_STEP: usize = 4;
/// The clock shows seconds, so this is what makes it tick. The renderer
/// writes only the rows that changed, so a second's repaint is the bar's own
/// rows rather than the screen.
const TICK: Duration = Duration::from_secs(1);

/// The network interface and what is known about it. Not `Copy`, which is why
/// `Readings` no longer is: the interface's NAME is read from a directory and
/// so is owned rather than borrowed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Link {
    pub name: Option<String>,
    pub up: Option<bool>,
    pub address: Address,
}

/// What is known about the interface's address, which is three states and not
/// two. `/proc/net/fib_trie` does not say which INTERFACE a local address
/// belongs to, so "there is no address" and "there is one but it may not be
/// this interface's" are different claims — and printing the second as the
/// first tells an operator their link has no lease while the machine is
/// reachable.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Address {
    /// An address attributed to this interface.
    Known(String),
    /// The routing table has no non-loopback local address at all.
    Absent,
    /// There is an address, but nothing readable here attributes it.
    #[default]
    Unattributable,
}

/// Everything the bar shows, sampled together so one line cannot mix two
/// moments. Missing readings stay `None` rather than defaulting to zero: a
/// load of 0.00 and a load nobody could read are different claims.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Readings {
    pub load_centi: Option<u64>,
    temperature: CpuTemperature,
    battery: Battery,
    pub used_kb: Option<u64>,
    pub total_kb: Option<u64>,
    available_disk_kib: Option<u64>,
    pub uptime_secs: Option<u64>,
    pub epoch_secs: Option<u64>,
    pub link: Link,
    /// The output as the audio threads last read it, from the runtime
    /// rather than a file; `None` leaves the field off the line.
    pub audio: Option<crate::audio::Reading>,
    /// What the service says of a system update, or `None` for nothing.
    pub update: Option<Update>,
    /// The pixels the line has, from the runtime; `None` where nobody
    /// measured them.
    pub room: Option<usize>,
}

pub(crate) fn proc_text<'a>(
    admission: &Alloc,
    root: &Path,
    name: &[u8],
    bytes: &'a mut Vec<u8>,
) -> Option<&'a str> {
    let mut path = [0; 4096];
    let mut file = std::fs::File::open(sysfs_child(&mut path, root, &[name])?).ok()?;
    let mut chunk = [0; 4096];
    bytes.clear();
    loop {
        match file.read(&mut chunk) {
            Ok(0) => return std::str::from_utf8(bytes).ok(),
            Ok(n) => allocation::extend_from_slice_in(admission, bytes, chunk.get(..n)?).ok()?,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return None,
        }
    }
}

impl Readings {
    /// Read kernel statistics and the network manager's published status.
    pub fn sample(
        admission: &Alloc,
        bytes: &mut Vec<u8>,
        proc_root: &Path,
        sys_root: &Path,
        netd_status: &Path,
        home_volume: &Path,
        epoch_secs: Option<u64>,
    ) -> Self {
        let load_centi =
            proc_text(admission, proc_root, b"loadavg", bytes).and_then(parse_load_centi);
        let uptime_secs =
            proc_text(admission, proc_root, b"uptime", bytes).and_then(parse_uptime_secs);
        let meminfo = proc_text(admission, proc_root, b"meminfo", bytes);
        let total_kb = meminfo.and_then(|text| meminfo_kb(text, "MemTotal"));
        let available_kb = meminfo.and_then(|text| meminfo_kb(text, "MemAvailable"));
        Self {
            load_centi,
            temperature: CpuTemperature::sample(sys_root),
            battery: Battery::sample(sys_root),
            // Used is what a person means by "how much is gone", which is
            // total minus AVAILABLE — MemFree counts neither cache nor
            // reclaimable slab and reads alarmingly low on an idle machine.
            used_kb: match (total_kb, available_kb) {
                (Some(total), Some(available)) => Some(total.saturating_sub(available)),
                _ => None,
            },
            total_kb,
            available_disk_kib: std::fs::File::open(home_volume)
                .ok()
                .and_then(|directory| crate::sys::available_kib(&directory)),
            uptime_secs,
            epoch_secs,
            link: sample_link(admission, bytes, proc_root, sys_root, netd_status),
            audio: None,
            update: None,
            room: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum Battery {
    #[default]
    Absent,
    Unknown,
    Percent(u8),
}

impl Battery {
    fn sample(sys_root: &Path) -> Self {
        let mut path = [0; 4096];
        let Some(entries) = sysfs_child(&mut path, sys_root, &[b"class/power_supply"])
            .and_then(|dir| std::fs::read_dir(dir).ok())
        else {
            return Self::Absent;
        };
        let mut count = 0u64;
        let mut sum = 0u64;
        let mut weighted = Some((0u128, 0u128));
        let mut missing = Self::Absent;
        for entry in entries.flatten() {
            let supply = entry.path();
            let mut buf = [0; 64];
            if attribute(&supply, &[b"type"], &mut buf) != Some("Battery")
                || attribute(&supply, &[b"scope"], &mut buf) == Some("Device")
                || attribute(&supply, &[b"present"], &mut buf) == Some("0")
            {
                continue;
            }
            missing = Self::Unknown;
            let read = |name: &[u8]| {
                attribute(&supply, &[name], &mut [0; 64])?
                    .parse::<u64>()
                    .ok()
            };
            let Some(percent) = read(b"capacity").filter(|&n| n <= 100) else {
                continue;
            };
            sum += percent;
            count += 1;
            // Combine packs by usable size only when all report comparable units.
            weighted = weighted.and_then(|(total, size)| {
                let full = u128::from(read(b"energy_full").filter(|&n| n > 0)?);
                Some((total + full * u128::from(percent), size + full))
            });
        }
        if count == 0 {
            return missing;
        }
        let (total, size) = weighted.unwrap_or((u128::from(sum), u128::from(count)));
        Self::Percent(((total + size / 2) / size) as u8)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CpuTemperature(Option<i32>);

impl CpuTemperature {
    fn sample(sys_root: &Path) -> Self {
        let mut path = [0; 4096];
        let readings = sysfs_child(&mut path, sys_root, &[b"class/hwmon"])
            .and_then(|class| std::fs::read_dir(class).ok());
        let hottest = readings
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .filter_map(|entry| {
                let chip = entry.path();
                let mut name = [0; 64];
                let driver = attribute(&chip, &[b"name"], &mut name)?;
                let millidegrees = |file: &[u8]| {
                    let mut value = [0; 64];
                    attribute(&chip, &[file], &mut value)?
                        .parse::<i32>()
                        .ok()
                        .filter(|v| (-273_150..=200_000).contains(v))
                };
                match driver {
                    "coretemp" => millidegrees(b"temp1_input"),
                    // Tdie is the die reading. Tctl can include a fan-control offset.
                    "k10temp" => {
                        millidegrees(b"temp2_input").or_else(|| millidegrees(b"temp1_input"))
                    }
                    _ => None,
                }
            })
            .max();
        Self(hottest.map(|m| (m + m.signum() * 500) / 1000))
    }
}

impl std::fmt::Display for CpuTemperature {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(degrees) => write!(f, "{degrees}°C"),
            None => f.write_str("?"),
        }
    }
}

// Kernel attribute names and values are small. Keep the per-tick path and
// read buffers bounded, including when a test supplies its own sysfs root.
fn sysfs_child<'a>(buffer: &'a mut [u8], dir: &Path, parts: &[&[u8]]) -> Option<&'a Path> {
    let mut output = &mut *buffer;
    let length = output.len();
    output.write_all(dir.as_os_str().as_bytes()).ok()?;
    for part in parts {
        output.write_all(b"/").ok()?;
        output.write_all(part).ok()?;
    }
    let used = length - output.len();
    Some(Path::new(std::ffi::OsStr::from_bytes(buffer.get(..used)?)))
}

fn attribute<'a>(dir: &Path, parts: &[&[u8]], buffer: &'a mut [u8; 64]) -> Option<&'a str> {
    let mut path = [0; 4096];
    let mut file = std::fs::File::open(sysfs_child(&mut path, dir, parts)?).ok()?;
    let n = file.read(buffer).ok()?;
    if n == buffer.len() {
        return None;
    }
    std::str::from_utf8(buffer.get(..n)?).ok().map(str::trim)
}

fn link_state<'a>(sys_root: &Path, name: &str, value: &'a mut [u8; 64]) -> Option<&'a str> {
    attribute(
        sys_root,
        &[b"class/net", name.as_bytes(), b"operstate"],
        value,
    )
}

fn connected_link(admission: &Alloc, sys_root: &Path, status: &Path) -> Option<Link> {
    // td-netd renames each snapshot into place. Reopen it each tick and read
    // only the prefix containing the interface and address, even for long DNS lists.
    let mut prefix = [0; 64];
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800) // O_NOFOLLOW | O_NONBLOCK
        .open(status)
        .ok()?;
    let n = file.read(&mut prefix).ok()?;
    let text = std::str::from_utf8(prefix.get(..n)?).ok()?;
    let (name, lease) = text.split_once(": connected, address ")?;
    let (ip, _) = lease.split_once(" netmask ")?;
    if name.is_empty()
        || name.len() > 15
        || matches!(name, "." | ".." | "lo")
        || name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '/' | ':'))
    {
        return None;
    }
    let address: std::net::Ipv4Addr = ip.parse().ok()?;
    if address.is_unspecified() || address.is_loopback() {
        return None;
    }
    let mut value = [0; 64];
    let state = link_state(sys_root, name, &mut value)?;
    let name = allocation::string_in(admission, name).ok();
    let address = name
        .as_ref()
        .and_then(|_| allocation::string_in(admission, ip).ok());
    Some(Link {
        name,
        up: operational(state),
        address: address.map_or(Address::Unattributable, Address::Known),
    })
}

/// The interface, whether it is up, and its address. Each is answered on its
/// own: a name with no operstate is still worth showing, and an address with
/// no name is not a thing this can produce.
fn sample_link(
    admission: &Alloc,
    bytes: &mut Vec<u8>,
    proc_root: &Path,
    sys_root: &Path,
    netd_status: &Path,
) -> Link {
    if let Some(link) = connected_link(admission, sys_root, netd_status) {
        return link;
    }
    let (name, single) = primary_interface(admission, sys_root);
    let up = name.as_deref().and_then(|name| {
        // `operstate` over `carrier`: reading `carrier` on a down interface is
        // an EINVAL rather than a `0`, so the two failure modes would be the
        // same answer here.
        operational(link_state(sys_root, name, &mut [0; 64])?)
    });
    // Only ONE interface makes the address attributable. The dump says which
    // addresses exist and not whose they are, so with a second interface
    // present `NET eth0 <eth1's address>` is a well-formed line that is simply
    // wrong — and a lease on the interface that is NOT named is exactly the
    // case a two-NIC machine hits. Not read at all when nothing was named,
    // since the kernel walks the trie under RCU on every read of that file.
    let address = match name {
        Some(_) if single => proc_text(admission, proc_root, b"net/fib_trie", bytes)
            .map_or(Address::Unattributable, |text| local_ipv4(admission, text)),
        Some(_) => Address::Unattributable,
        None => Address::Unattributable,
    };
    Link { name, up, address }
}

/// `operstate`'s value, and only the two of them that MEAN something. A driver
/// with no carrier reporting writes `unknown`, which is not evidence of a down
/// link — reading it as one would put DOWN beside a working interface, and
/// suppress the address with it. `dormant`, `testing` and `notpresent` are
/// equally not an answer to the question the bar is asking.
fn operational(text: &str) -> Option<bool> {
    match text.trim() {
        "up" => Some(true),
        "down" | "lowerlayerdown" => Some(false),
        _ => None,
    }
}

/// Prefer Ethernet, breaking ties by the lossy name as td-netd does.
fn primary_interface(admission: &Alloc, sys_root: &Path) -> (Option<String>, bool) {
    let mut path = [0; 4096];
    let Some(entries) = sysfs_child(&mut path, sys_root, &[b"class/net"])
        .and_then(|dir| std::fs::read_dir(dir).ok())
    else {
        return (None, false);
    };
    let mut best: Option<String> = None;
    let mut count = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name == "lo" {
            continue;
        }
        count = count.saturating_add(1);
        let name = match name.into_string() {
            Ok(name) => name,
            Err(raw) => {
                let mut name = String::new();
                let length = raw
                    .as_bytes()
                    .utf8_chunks()
                    .map(|part| part.valid().len() + if part.invalid().is_empty() { 0 } else { 3 })
                    .sum();
                if allocation::reserve_string_in(admission, &mut name, length).is_err() {
                    return (None, false);
                }
                for part in raw.as_bytes().utf8_chunks() {
                    if allocation::push_str_in(admission, &mut name, part.valid()).is_err()
                        || (!part.invalid().is_empty()
                            && allocation::push_str_in(admission, &mut name, "\u{fffd}").is_err())
                    {
                        return (None, false);
                    }
                }
                name
            }
        };
        if best
            .as_ref()
            .is_none_or(|old| (!name.starts_with('e'), &name) < (!old.starts_with('e'), old))
        {
            best = Some(name);
        }
    }
    (best, count == 1)
}

/// Kernel fallback when td-netd has no usable connected snapshot.
/// A local address is a `/32 host LOCAL` leaf, whose value is on the `|--` line
/// above it. Loopback is skipped, and an ambiguous answer — more than one
/// non-loopback local address — is refused rather than guessed at, since the
/// table does not say which interface a leaf belongs to.
fn local_ipv4(admission: &Alloc, text: &str) -> Address {
    let mut previous: Option<&str> = None;
    let mut found: Option<&str> = None;
    for line in text.lines() {
        let trimmed = line.trim();
        // Taken at the TOP of every iteration, so an address is only ever
        // claimed by the line DIRECTLY below it. Carrying it further makes a
        // `/24 link UNICAST` in between invisible, and the leaf below that
        // inherits an address which is not its own.
        let above = previous.take();
        if let Some(address) = trimmed.strip_prefix("|-- ") {
            previous = Some(address.trim());
            continue;
        }
        if !trimmed.starts_with("/32 host LOCAL") {
            continue;
        }
        let Some(address) = above else {
            continue;
        };
        if address.starts_with("127.") {
            continue;
        }
        match found {
            // The same address appears in both the `Main` and `Local` tables,
            // which is agreement rather than ambiguity.
            Some(seen) if seen == address => {}
            Some(_) => return Address::Unattributable,
            None => found = Some(address),
        }
    }
    match found {
        Some(address) => allocation::string_in(admission, address)
            .map_or(Address::Unattributable, Address::Known),
        None => Address::Absent,
    }
}

/// `/proc/loadavg`'s first field, as hundredths. Parsed as two integers
/// rather than a float because the shape is fixed and `f64` would make
/// rounding a question nobody needs to answer.
fn parse_load_centi(text: &str) -> Option<u64> {
    let field = text.split_ascii_whitespace().next()?;
    let (whole, fraction) = match field.split_once('.') {
        Some((whole, fraction)) => (whole, fraction),
        None => (field, "0"),
    };
    let whole: u64 = whole.parse().ok()?;
    // Two digits, PADDED rather than required: the kernel writes `%lu.%02lu`
    // so a shorter one cannot appear here, but reading `1.5` as `1.00` is the
    // wrong answer rather than a refusal, and this is the arithmetic that
    // would carry it.
    let digits = fraction.get(..2).unwrap_or(fraction);
    let hundredths: u64 = match digits.len() {
        0 => 0,
        1 => digits.parse::<u64>().ok()?.checked_mul(10)?,
        _ => digits.parse().ok()?,
    };
    whole.checked_mul(100)?.checked_add(hundredths)
}

/// A named `/proc/meminfo` line's kB value. A line without a colon is
/// SKIPPED rather than ending the search: one malformed line must not hide
/// every field below it.
pub(crate) fn meminfo_kb(text: &str, name: &str) -> Option<u64> {
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        if key != name {
            continue;
        }
        return rest.split_ascii_whitespace().next()?.parse().ok();
    }
    None
}

/// `/proc/uptime`'s first field, whole seconds.
fn parse_uptime_secs(text: &str) -> Option<u64> {
    let field = text.split_ascii_whitespace().next()?;
    let whole = field.split_once('.').map_or(field, |(whole, _)| whole);
    whole.parse().ok()
}

/// Round to one decimal in the largest unit that keeps the number small.
/// Integer arithmetic throughout: a bar is not worth a float.
struct HumanBytes(u64);

impl std::fmt::Display for HumanBytes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kb = self.0;
        const UNITS: &[(u64, &str)] = &[(1024 * 1024 * 1024, "T"), (1024 * 1024, "G"), (1024, "M")];
        for (divisor, suffix) in UNITS {
            if kb >= *divisor {
                // The multiply is done in `u128`. `kb.saturating_mul(10)` clamps
                // above `u64::MAX / 10` and the clamp happens BEFORE the divide,
                // so it does not bound the answer — it divides it by ten, and
                // reports a tenth of the truth as though it were a number.
                let tenths =
                    u64::try_from(u128::from(kb).saturating_mul(10) / u128::from(*divisor))
                        .unwrap_or(u64::MAX);
                return write!(f, "{}.{}{suffix}", tenths / 10, tenths % 10);
            }
        }
        write!(f, "{kb}K")
    }
}

struct DiskFree(Option<u64>);

impl std::fmt::Display for DiskFree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(kib) => HumanBytes(kib).fmt(f),
            None => f.write_str("?"),
        }
    }
}

/// Days, hours and minutes — seconds would churn the line for nothing, and
/// nobody reads an uptime to that resolution.
struct Uptime(u64);
impl std::fmt::Display for Uptime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let minutes = self.0 / 60;
        let days = minutes / (60 * 24);
        if days > 0 {
            write!(f, "{days}D ")?;
        }
        write!(f, "{:02}:{:02}", minutes / 60 % 24, minutes % 60)
    }
}

/// The status line and where its audio field is: the byte range of the
/// field's own text, the gap after it left out. Kept together so the hit
/// test asks of the line the bar is showing, not of a newer reading.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub text: String,
    pub audio: Option<std::ops::Range<usize>>,
}

/// The gap after each field but the clock.
const GAP: &str = "  ";

/// What an update's words take the place of when the line would not fit
/// beside them, in the order it goes: a whole field each time, so the state,
/// the audio field and the clock are never cut for a reading.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum Yield {
    Nothing,
    Uptime,
    Free,
    Temperature,
    Load,
    Memory,
    Network,
    /// What follows the update's state.
    Detail,
    Battery,
}

const YIELDS: &[Yield] = &[
    Yield::Nothing,
    Yield::Uptime,
    Yield::Free,
    Yield::Temperature,
    Yield::Load,
    Yield::Memory,
    Yield::Network,
    Yield::Detail,
    Yield::Battery,
];

/// The line, left to right. A reading that could not be taken shows its
/// label with `?` rather than vanishing, so a bar with a broken source looks
/// broken instead of looking like a machine with less to report. Only an
/// update's words make fields give way; without them the line is clipped.
fn line(
    admission: &Alloc,
    clock: &Clock,
    readings: &Readings,
) -> Result<Status, allocation::FormatError> {
    let mut buffer = [0; 64];
    let clock = clock.stamp_into(readings.epoch_secs, &mut buffer);
    let mut fields = StatusFields {
        readings,
        clock,
        yielded: Yield::Nothing,
    };
    if let (Some(_), Some(room)) = (readings.update, readings.room) {
        for &yielded in YIELDS {
            fields.yielded = yielded;
            if displayed_width(&fields) <= room {
                break;
            }
        }
    }
    let mut text = String::new();
    allocation::reserve_string_in(admission, &mut text, displayed_len(&fields))
        .map_err(|_| allocation::FormatError::Allocation)?;
    allocation::write_fmt_in(admission, &mut text, format_args!("{fields}"))?;
    // The field ends where the gap before the clock begins.
    let audio = readings.audio.and_then(|reading| {
        let end = text
            .len()
            .checked_sub(clock.len())?
            .checked_sub(GAP.len())?;
        let start = end.checked_sub(displayed_len(reading.field()))?;
        Some(start..end)
    });
    Ok(Status { text, audio })
}

struct StatusFields<'a> {
    readings: &'a Readings,
    clock: &'a str,
    yielded: Yield,
}

impl StatusFields<'_> {
    fn keeps(&self, field: Yield) -> bool {
        self.yielded < field
    }
}

impl std::fmt::Display for StatusFields<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let readings = self.readings;
        if let Some(update) = readings.update {
            let short = !self.keeps(Yield::Detail);
            write!(f, "{}{GAP}", Words { update, short })?;
        }
        if self.keeps(Yield::Network) {
            f.write_str("NET ")?;
            match (
                &readings.link.name,
                readings.link.up,
                &readings.link.address,
            ) {
                (None, _, _) => f.write_str("?")?,
                (Some(name), Some(false), _) => write!(f, "{name} DOWN")?,
                (Some(name), up, address) => {
                    let state = match (address, up) {
                        (Address::Known(value), _) => value.as_str(),
                        (Address::Absent, Some(true)) => "UP",
                        (Address::Unattributable, Some(true)) => "UP ?",
                        _ => "?",
                    };
                    write!(f, "{name} {state}")?;
                }
            }
            f.write_str(GAP)?;
        }
        if self.keeps(Yield::Battery) {
            match readings.battery {
                Battery::Absent => (),
                Battery::Unknown => write!(f, "BAT ?{GAP}")?,
                Battery::Percent(percent) => write!(f, "BAT {percent}%{GAP}")?,
            }
        }
        if self.keeps(Yield::Load) {
            match readings.load_centi {
                Some(load) => write!(f, "LOAD {}.{:02}{GAP}", load / 100, load % 100)?,
                None => write!(f, "LOAD ?{GAP}")?,
            }
        }
        if self.keeps(Yield::Temperature) {
            write!(f, "TEMP {}{GAP}", readings.temperature)?;
        }
        if self.keeps(Yield::Memory) {
            match (readings.used_kb, readings.total_kb) {
                (Some(used), Some(total)) => {
                    write!(f, "MEM {}/{}{GAP}", HumanBytes(used), HumanBytes(total))?;
                }
                _ => write!(f, "MEM ?{GAP}")?,
            }
        }
        if self.keeps(Yield::Free) {
            write!(f, "FREE {}{GAP}", DiskFree(readings.available_disk_kib))?;
        }
        if self.keeps(Yield::Uptime) {
            match readings.uptime_secs {
                Some(secs) => write!(f, "UP {}{GAP}", Uptime(secs))?,
                None => write!(f, "UP ?{GAP}")?,
            }
        }
        write!(f, "{}{}", AudioField(readings.audio), self.clock)
    }
}

/// `measure` summed over the pieces `shown` displays, kept nowhere.
fn displayed(shown: impl std::fmt::Display, measure: fn(&str) -> usize) -> usize {
    struct Sum(usize, fn(&str) -> usize);
    impl std::fmt::Write for Sum {
        fn write_str(&mut self, text: &str) -> std::fmt::Result {
            self.0 = self.0.saturating_add((self.1)(text));
            Ok(())
        }
    }
    let mut sum = Sum(0, measure);
    let _ = std::fmt::Write::write_fmt(&mut sum, format_args!("{shown}"));
    sum.0
}

/// How many bytes `shown` displays as.
fn displayed_len(shown: impl std::fmt::Display) -> usize {
    displayed(shown, str::len)
}

/// How many pixels `shown` takes on the line.
fn displayed_width(shown: impl std::fmt::Display) -> usize {
    displayed(shown, Text::width)
}

/// The audio field and the gap after it, or nothing: just before the
/// clock, so the clock keeps the right edge.
struct AudioField(Option<crate::audio::Reading>);

impl std::fmt::Display for AudioField {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(reading) => write!(out, "{}{GAP}", reading.field()),
            None => Ok(()),
        }
    }
}

/// The workspaces the strip names: those holding a window, and the ACTIVE one
/// whether or not it holds anything. An operator who switches to an empty
/// workspace would otherwise have nothing on screen saying where they went —
/// the screen is bare either way, and the bar is what tells the two apart.
///
/// Takes the occupied list by value because it is already allocated: the only
/// edit is the active one. Sorted here rather than trusted to arrive that way
/// — it does, `Layout` keeping its workspaces in a `BTreeMap` — because the
/// order this returns is the order they are DRAWN in, and nine numbers cost
/// nothing to sort beside depending on the container type of another module.
/// `spare` is an empty workspace to drag ONTO, named by the layout because the
/// range of workspace numbers is its business rather than the bar's. Merged
/// like the active one — the strip is a set of numbers in order, and where each
/// came from stops mattering once it is in.
pub fn desks(mut occupied: Vec<u8>, active: u8, spare: Option<u8>) -> Vec<u8> {
    occupied.push(active);
    occupied.extend(spare);
    occupied.sort_unstable();
    occupied.dedup();
    occupied
}

/// Each cell as `(number, left, width)`, in the order they are drawn.
///
/// Shared by the painting and the hit test rather than walked twice: a drop
/// lands on the cell an operator aimed at, and two walks that disagreed about
/// where a cell starts would put the window on the workspace NEXT to the one
/// they were pointing at, with the ink saying otherwise.
fn cells(desks: &[u8]) -> impl Iterator<Item = (u8, usize, usize)> + '_ {
    let mut left = LAUNCHER_WIDTH;
    desks.iter().map(move |number| {
        let width = desk_width(*number);
        let at = left;
        left = left.saturating_add(width);
        (*number, at, width)
    })
}

/// The workspace whose cell contains the point, if the strip does at all.
///
/// The bar spans the output's whole width, but only the cells are a workspace:
/// the status line beside them names nothing to drop onto, so a release there
/// answers `None` and is a cancelled drag rather than a move to whichever
/// workspace happens to be last.
pub fn desk_at(desks: &[u8], x: usize, y: usize) -> Option<u8> {
    if y >= BAR_HEIGHT {
        return None;
    }
    // A loop rather than the iterator method that would read more naturally:
    // the bootstrap ladder's guard scans this source for that name and cannot
    // tell an iterator from GNU findutils.
    for (number, left, width) in cells(desks) {
        if x >= left && x < left.saturating_add(width) {
            return Some(number);
        }
    }
    None
}

/// Whether the point is on the launcher's button. Not a workspace, so
/// `desk_at` answers `None` there and a drag released on it is cancelled.
pub fn launcher_at(x: usize, y: usize) -> bool {
    y < BAR_HEIGHT && x < LAUNCHER_WIDTH
}

/// Where the workspace strip ends.
fn strip_end(desks: &[u8]) -> usize {
    cells(desks).fold(LAUNCHER_WIDTH, |_, (_, at, width)| at.saturating_add(width))
}

/// A pending launch's cell as `(left, width)`, after the workspaces.
fn launch_cell(desks: &[u8], launch: &str) -> (usize, usize) {
    let strip = strip_end(desks);
    let width = Text::width(launch).saturating_add(LAUNCH_PAD.saturating_mul(2));
    (strip.saturating_add(TEXT_LEFT), width)
}

/// Where the status line starts: after the workspaces and any pending
/// launch's cell. One answer for the painting and the hit test, as
/// `cells` is for the strip.
pub fn status_left(desks: &[u8], launch: Option<&str>) -> usize {
    let left = match launch {
        Some(launch) => {
            let (at, width) = launch_cell(desks, launch);
            at.saturating_add(width)
        }
        None => strip_end(desks),
    };
    left.saturating_add(TEXT_LEFT)
}

/// Whether the point is on the audio field, the `span` of the status line
/// `text` drawn from `status_left`.
pub fn audio_at(
    desks: &[u8],
    launch: Option<&str>,
    text: &str,
    span: &std::ops::Range<usize>,
    x: usize,
    y: usize,
) -> bool {
    if y >= BAR_HEIGHT {
        return false;
    }
    let (Some(before), Some(field)) = (text.get(..span.start), text.get(span.start..span.end))
    else {
        return false;
    };
    let start = status_left(desks, launch).saturating_add(Text::width(before));
    x >= start && x < start.saturating_add(Text::width(field))
}

/// The bars of the button's mark, as rectangles in the strip.
fn launcher_mark() -> impl Iterator<Item = (usize, usize, usize, usize)> {
    let left = LAUNCHER_WIDTH.saturating_sub(MARK_WIDTH) / 2;
    let span = MARK_STEP.saturating_mul(2).saturating_add(MARK_THICK);
    let top = BAR_HEIGHT.saturating_sub(span) / 2;
    (0..3usize).map(move |bar| {
        (
            left,
            top.saturating_add(bar.saturating_mul(MARK_STEP)),
            MARK_WIDTH,
            MARK_THICK,
        )
    })
}

/// The cell a workspace is drawn in, for a caller that has to draw something
/// else over it.
pub fn desk_cell(desks: &[u8], number: u8) -> Option<(usize, usize)> {
    for (candidate, left, width) in cells(desks) {
        if candidate == number {
            return Some((left, width));
        }
    }
    None
}

/// `number` in decimal, written into a caller's buffer. The compositor draws
/// this every frame, so it is a stack buffer and not a `String`: three digits
/// bound a `u8`, and both the label and the width a cell needs are measured
/// through here, which is what stops the two disagreeing about a two-digit
/// number.
///
/// The bytes are ASCII by construction, so the `from_utf8` cannot fail; the
/// empty string is what an impossible failure draws, since this crate does not
/// unwrap.
fn decimal(number: u8, buffer: &mut [u8; 3]) -> &str {
    let mut at = buffer.len();
    let mut left = number;
    loop {
        at = at.saturating_sub(1);
        if let Some(slot) = buffer.get_mut(at) {
            *slot = b'0'.saturating_add(left % 10);
        }
        left /= 10;
        if left == 0 || at == 0 {
            break;
        }
    }
    buffer
        .get(at..)
        .and_then(|of| std::str::from_utf8(of).ok())
        .unwrap_or("")
}

/// How wide `number` draws in the strip, cell air included.
fn desk_width(number: u8) -> usize {
    let mut buffer = [0u8; 3];
    Text::width(decimal(number, &mut buffer)).saturating_add(DESK_PAD.saturating_mul(2))
}

/// How far into its cell a label starts. Each face centres a glyph's advance
/// across its text cell, so centring the text cells centres the ink, which
/// matters inside the active cell, where a solid block surrounds it.
fn label_inset(cell_width: usize, label: &str) -> usize {
    cell_width.saturating_sub(Text::width(label)) / 2
}

pub(crate) fn paint_launcher_button(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    launcher_open: bool,
) {
    // The button is inverted while the launcher is up, as the active
    // workspace is: it says what the overlay came from.
    let mark = if launcher_open {
        let button = (0, 0, LAUNCHER_WIDTH, BAR_HEIGHT);
        ui::fill(frame, width, height, stride, button, INK);
        BACKGROUND
    } else {
        INK
    };
    for rect in launcher_mark() {
        ui::fill(frame, width, height, stride, rect, mark);
    }
}

/// Paint the strip across the top. The caller owns both the workspaces and
/// the text, so this never reads a clock, a file, or a layout — the same
/// split the launcher and the sheet have.
///
/// The launcher's button is LEFTMOST, the workspaces follow it, a pending
/// launch's cell follows them and the status line follows that, which is
/// where an operator looks for them and is also the order that survives a
/// narrow output: the strip is clipped from the right, so what gives way
/// first is the end of the status line rather than where the operator is.
#[allow(clippy::too_many_arguments)]
pub fn paint(
    frame: &mut [u8],
    width: usize,
    height: usize,
    stride: usize,
    face: &Text,
    desks: &[u8],
    active: u8,
    launcher_open: bool,
    launch: Option<&str>,
    text: &str,
) {
    // Not clamped to `height`: both primitives clip against it, and a second
    // clamp here would read as though they did not.
    let bar = (0, 0, width, BAR_HEIGHT);
    ui::fill(frame, width, height, stride, bar, BACKGROUND);
    paint_launcher_button(frame, width, height, stride, launcher_open);
    let mut label = [0u8; 3];
    for (number, at, cell_width) in cells(desks) {
        let cell = (at, 0, cell_width, BAR_HEIGHT);
        // The active workspace is the strip's own two colours EXCHANGED. It
        // needs no third colour and no glyph beside the number, and inverse
        // video says "you are here" without the operator being told which of
        // two shades of one hue means what.
        let colors = if number == active {
            ui::fill(frame, width, height, stride, cell, INK);
            (BACKGROUND, INK)
        } else {
            (INK, BACKGROUND)
        };
        let written = decimal(number, &mut label);
        face.draw(
            frame,
            width,
            height,
            stride,
            (at.saturating_add(label_inset(cell.2, written)), TEXT_TOP),
            written,
            colors,
            cell,
        );
    }
    // A pending launch's state, in inverse video after the workspaces: it
    // is the one thing on the strip waiting on the operator's request, and
    // the status line, which gives way from the right, follows it.
    if let Some(launch) = launch {
        let (at, cell_width) = launch_cell(desks, launch);
        let cell = (at, 0, cell_width, BAR_HEIGHT);
        ui::fill(frame, width, height, stride, cell, INK);
        face.draw(
            frame,
            width,
            height,
            stride,
            (at.saturating_add(LAUNCH_PAD), TEXT_TOP),
            launch,
            (BACKGROUND, INK),
            cell,
        );
    }
    // What keeps the status line off the cells TODAY is where it starts: a
    // line is drawn rightwards from there and cannot reach back. The clip
    // rectangle is what keeps that true of a line positioned any other way —
    // right-aligned, say — and it costs nothing to narrow, since a narrower
    // clip can only ever remove drawing.
    let text_left = status_left(desks, launch);
    face.draw(
        frame,
        width,
        height,
        stride,
        (text_left, TEXT_TOP),
        text,
        (INK, BACKGROUND),
        (text_left, 0, width.saturating_sub(text_left), BAR_HEIGHT),
    );
}

/// Said once per compositor process, since the offset on the bar does not
/// name the zone and an installed system's choice should be observable by
/// name: the zone, `none` when no setting selected UTC, or `unavailable`.
fn zone_report(clock: &Clock) -> String {
    let name = match clock {
        Clock::Local { name, .. } => name.as_str(),
        Clock::Utc => "none",
        Clock::Unavailable => "unavailable",
    };
    format!("\ntd-compositor: clock zone {name}\n")
}

/// At most this many failures are named between good paints. Deduplication
/// alone bounds the REPEATED fault and not the alternating one: a framebuffer
/// failing every other paint, or two faults taking turns, is a fresh error
/// every tick to a record that remembers only the last.
const MAX_REPORTS: usize = 4;

/// One line per DISTINCT failure rather than one per tick, and a hard stop
/// after `MAX_REPORTS` of them. The retry is not optional — `set_status` puts
/// the previous line back when a paint fails, so the next second's text
/// differs and the paint is attempted again — and an output broken for good
/// would otherwise write a line a second forever, burying whatever else the
/// session had to say.
#[derive(Default)]
struct Reported {
    last: Option<String>,
    since_good: usize,
}

impl Reported {
    /// What to print for this outcome, if anything. A paint that worked clears
    /// the record, so a fault that returns after the bar recovered is named
    /// again rather than swallowed for the life of the session.
    fn note(&mut self, admission: &Alloc, error: Option<String>) -> Option<String> {
        let Some(mut error) = error else {
            self.last = None;
            self.since_good = 0;
            return None;
        };
        if self.last.as_ref() == Some(&error) {
            return None;
        }
        if self.since_good >= MAX_REPORTS {
            return None;
        }
        let next = self.since_good + 1;
        if next == MAX_REPORTS {
            allocation::push_str_in(admission, &mut error, " (silent until a paint succeeds)")
                .ok()?;
            self.last = None;
        } else {
            self.last = Some(allocation::string_in(admission, &error).ok()?);
        }
        self.since_good = next;
        Some(error)
    }
}

/// What one sample decided. `Poisoned` means another thread panicked holding
/// the runtime: nothing this one does can help, and looping on it would spin a
/// core printing.
#[derive(Debug, Eq, PartialEq)]
enum Tick {
    Continue(Option<String>),
    Poisoned,
}

/// One sample published. Split out of the loop so the WIRING is reachable from
/// a test — the record, the report, and releasing the lock before printing are
/// each things a refactor can quietly drop while `Reported`'s own tests stay
/// green. `epoch_secs` is a parameter for the same reason the `/proc` root is.
fn tick(
    admission: &Alloc,
    runtime: &Mutex<crate::runtime::Runtime>,
    mut readings: Readings,
    clock: &Clock,
    reported: &mut Reported,
) -> Tick {
    (readings.audio, readings.room) = match runtime.lock() {
        Ok(runtime) => (runtime.audio_shown(), Some(runtime.bar_room())),
        Err(_) => return Tick::Poisoned,
    };
    let Ok(line) = line(admission, clock, &readings) else {
        // Keep the previous line and retry on the next tick.
        return Tick::Continue(None);
    };
    // The guard is released BEFORE anything is printed. `eprintln!` takes
    // stderr's own lock and blocks on a slow console, and holding the runtime
    // across that would stop the compositor over the least important thing on
    // the screen — the opposite of what the reporting is for.
    let outcome = match runtime.lock() {
        Ok(mut runtime) => runtime.set_bar_status(line),
        Err(_) => return Tick::Poisoned,
    };
    Tick::Continue(reported.note(admission, outcome.err()))
}

/// Sample and publish on a cadence. A compositor with no timer repaints only
/// on input, so a clock would sit at the moment the machine booted; this is
/// the only thing in the process that wakes without one.
pub fn start(
    runtime: Arc<Mutex<crate::runtime::Runtime>>,
    proc_root: PathBuf,
    sys_root: PathBuf,
) -> Result<(), String> {
    // `thread::Builder`, not `thread::spawn`: the latter PANICS when the OS
    // refuses a thread, which would take the session down over the least
    // important thing on the screen.
    thread::Builder::new()
        .name("td-status-bar".to_string())
        .spawn(move || {
            let (mut clock, mut timezone_name) = match Clock::load_snapshot(
                Path::new("/etc/timezone"),
                Path::new("/etc/zoneinfo"),
            ) {
                Ok(clock) => clock,
                Err(error) => {
                    eprintln!("td-compositor: status bar: {error}");
                    (Clock::Unavailable, None)
                }
            };
            // One write beginning a line of its own, as the boot markers are:
            // the console is shared with other writers' unterminated output.
            let mut out = io::stdout().lock();
            let _ = out
                .write_all(zone_report(&clock).as_bytes())
                .and_then(|()| out.flush());
            drop(out);
            let mut reported = Reported::default();
            let mut proc_bytes = Vec::new();
            let mut updates = Watch::default();
            loop {
                clock.reload_if_changed(
                    &mut timezone_name,
                    Path::new("/etc/timezone"),
                    Path::new("/etc/zoneinfo"),
                );
                // A paint failure is REPORTED, never fatal: the bar is the
                // least important thing on the screen and must not take the
                // session down with it.
                let admission = Alloc::UNLIMITED;
                let mut readings = Readings::sample(
                    &admission,
                    &mut proc_bytes,
                    &proc_root,
                    &sys_root,
                    Path::new("/run/td-netd/status"),
                    Path::new("/var/home"),
                    unix_epoch_secs(),
                );
                readings.update = updates.sample(
                    &Files {
                        job: Path::new("/run/td-update-status/job"),
                        ready: Path::new("/run/td-update-status/ready"),
                        selector: Path::new("/run/td-volume/td/boot/current"),
                    },
                    readings.uptime_secs,
                    Instant::now(),
                );
                match tick(&admission, &runtime, readings, &clock, &mut reported) {
                    Tick::Continue(report) => {
                        if let Some(report) = report {
                            eprintln!("td-compositor: status bar: {report}");
                        }
                    }
                    Tick::Poisoned => {
                        eprintln!("td-compositor: status bar: runtime poisoned, clock stopped");
                        return;
                    }
                }
                // Keep the one-second sampler cadence. Only an open microphone
                // needs intermediate paints for the arriving 200 ms blocks.
                let next = Instant::now() + TICK;
                while runtime.lock().is_ok_and(|mut rt| rt.voice_tick())
                    && next.saturating_duration_since(Instant::now()) > Duration::from_millis(200)
                {
                    thread::sleep(Duration::from_millis(200));
                }
                thread::sleep(next.saturating_duration_since(Instant::now()));
            }
        })
        .map(|_| ())
        .map_err(|error| format!("spawn status bar thread: {error}"))
}

/// Wall clock as UNIX seconds, or `None` before the epoch — which a machine
/// with no RTC and no network can genuinely report.
fn unix_epoch_secs() -> Option<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::text::CELL_WIDTH;
    use std::sync::atomic::{AtomicU64, Ordering};

    static UNLIMITED: Alloc = Alloc::UNLIMITED;
    static SEQ: AtomicU64 = AtomicU64::new(0);

    fn line(clock: &Clock, readings: &Readings) -> String {
        super::line(&UNLIMITED, clock, readings).unwrap().text
    }

    struct Fixture {
        _root: crate::temp_dir::TempDir,
        netd_status: PathBuf,
        proc_root: std::path::PathBuf,
        sys_root: std::path::PathBuf,
    }

    impl Fixture {
        /// No interfaces and no routing table, so the network field reads as
        /// unanswerable — which is what every test that predates it expects.
        fn new(loadavg: &str, meminfo: &str, uptime: &str) -> Self {
            Self::with_net(loadavg, meminfo, uptime, &[], "")
        }

        fn sample(&self, epoch_secs: Option<u64>) -> Readings {
            Readings::sample(
                &UNLIMITED,
                &mut Vec::new(),
                &self.proc_root,
                &self.sys_root,
                &self.netd_status,
                &self.proc_root.join("missing-home"),
                epoch_secs,
            )
        }

        fn with_net(
            loadavg: &str,
            meminfo: &str,
            uptime: &str,
            interfaces: &[(&str, &str)],
            fib_trie: &str,
        ) -> Self {
            let root = crate::temp_dir::TempDir::new("td-bar").unwrap();
            let proc_root = root.path().join("proc");
            let sys_root = root.path().join("sys");
            std::fs::create_dir_all(&proc_root).unwrap();
            std::fs::write(proc_root.join("loadavg"), loadavg).unwrap();
            std::fs::write(proc_root.join("meminfo"), meminfo).unwrap();
            std::fs::write(proc_root.join("uptime"), uptime).unwrap();
            if !fib_trie.is_empty() {
                let trie = proc_root.join("net/fib_trie");
                std::fs::create_dir_all(trie.parent().unwrap()).unwrap();
                std::fs::write(trie, fib_trie).unwrap();
            }
            for (name, operstate) in interfaces {
                let dir = sys_root.join("class").join("net").join(name);
                std::fs::create_dir_all(&dir).unwrap();
                std::fs::write(dir.join("operstate"), operstate).unwrap();
            }
            Self {
                netd_status: root.path().join("status"),
                _root: root,
                proc_root,
                sys_root,
            }
        }
    }

    /// The shape the kernel writes: every local address is a `/32 host LOCAL`
    /// leaf under the `|--` line carrying it, and the `Main` and `Local`
    /// tables both list it.
    const FIB_TRIE: &str = "\
Main:
  +-- 0.0.0.0/0 3 0 5
     |-- 10.0.2.0
        /24 link UNICAST
     |-- 10.0.2.15
        /32 host LOCAL
     |-- 127.0.0.0
        /8 host LOCAL
Local:
  +-- 0.0.0.0/0 3 0 5
     |-- 10.0.2.15
        /32 host LOCAL
     |-- 127.0.0.1
        /32 host LOCAL
";

    const MEMINFO: &str = "MemTotal:        8039384 kB\n\
                           MemFree:          204512 kB\n\
                           MemAvailable:    5242880 kB\n\
                           Buffers:          131072 kB\n";

    #[test]
    fn a_sample_reads_every_field_from_its_proc_root() {
        let fixture = Fixture::new("0.42 0.31 0.28 2/517 9182\n", MEMINFO, "187245.31 91.2\n");
        let readings = fixture.sample(Some(1_770_000_000));
        assert_eq!(readings.load_centi, Some(42));
        assert_eq!(readings.total_kb, Some(8_039_384));
        // Used is total minus AVAILABLE, not minus free.
        assert_eq!(readings.used_kb, Some(8_039_384 - 5_242_880));
        assert_eq!(readings.uptime_secs, Some(187_245));
        assert_eq!(
            line(&Clock::Utc, &readings),
            "NET ?  LOAD 0.42  TEMP ?  MEM 2.6G/7.6G  FREE ?  UP 2D 04:00  2026-02-02 02:40:00 UTC"
        );
    }

    #[test]
    fn the_bar_follows_system_batteries_and_ignores_accessories() {
        let fixture = Fixture::new("0.42 1 2", "", "");
        let class = fixture.sys_root.join("class/power_supply");
        let write = |name: &str, attr: &str, value: &str| {
            let dir = class.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(attr), value).unwrap();
        };
        let sample = || line(&Clock::Utc, &fixture.sample(Some(0)));
        let desktop = sample();
        write("AC", "type", "Mains\n");
        write("AC", "capacity", "100");
        write("mouse", "type", "Battery");
        write("mouse", "scope", "Device\n");
        write("mouse", "capacity", "47");
        write("pack", "type", "Battery\n");
        write("pack", "present", "0");
        assert_eq!(sample(), desktop);
        write("pack", "present", "1\n");
        for bad in ["", "101", "-1", "broken"] {
            write("pack", "capacity", bad);
            assert!(sample().contains("NET ?  BAT ?  LOAD 0.42"));
        }
        for percent in [0, 87, 100] {
            write("pack", "capacity", &format!("{percent}\n"));
            assert!(sample().contains(&format!("NET ?  BAT {percent}%  LOAD 0.42")));
        }
        write("BAT1", "type", "Battery");
        write("BAT1", "scope", "System");
        write("BAT1", "capacity", "0");
        assert!(sample().contains(" BAT 50% "));
        write("BAT1", "energy_full", "30000000");
        // A single weight cannot be used to compare the two packs.
        write("BAT1", "capacity", "1");
        assert!(sample().contains(" BAT 51% "));
        write("BAT1", "capacity", "bad");
        assert!(sample().contains(" BAT 100% "));
        write("BAT1", "capacity", "0");
        write("pack", "energy_full", "10000000");
        assert!(sample().contains(" BAT 25% "));
        write("BAT1", "present", "0");
        write("pack", "present", "0");
        assert_eq!(sample(), desktop);
    }

    #[test]
    fn cpu_temperature_is_the_hottest_readable_cpu_package_next_to_load() {
        let root = crate::temp_dir::TempDir::new("td-bar-temperature").unwrap();
        let chip = |id: &str, name: &str, control: &str, die: &str| {
            let dir = root.path().join("class/hwmon").join(id);
            std::fs::create_dir_all(&dir).unwrap();
            for (file, text) in [
                ("name", name),
                ("temp1_input", control),
                ("temp2_input", die),
            ] {
                std::fs::write(dir.join(file), text).unwrap();
            }
        };
        std::fs::write(root.path().join("loadavg"), "0.42 1 2").unwrap();
        let sample = || {
            line(
                &Clock::Utc,
                &Readings::sample(
                    &UNLIMITED,
                    &mut Vec::new(),
                    root.path(),
                    root.path(),
                    &root.path().join("status"),
                    root.path(),
                    Some(0),
                ),
            )
        };
        chip("hwmon0", "nvme", "99000", "100000");
        assert!(sample().contains("LOAD 0.42  TEMP ?  MEM"));
        chip("hwmon3", "k10temp", "85000", "60500");
        assert!(sample().contains("LOAD 0.42  TEMP 61°C  MEM"));
        chip("hwmon1", "coretemp", "72000", "89000");
        assert!(sample().contains("TEMP 72°C"));
        chip("hwmon3", "k10temp", "85000", "bad");
        assert!(sample().contains("TEMP 85°C"));
    }

    #[test]
    fn the_network_field_names_the_interface_and_its_address() {
        let fixture = Fixture::with_net(
            "0.42 0.31 0.28 2/517 9182\n",
            MEMINFO,
            "187245.31 91.2\n",
            &[("eth0", "up\n"), ("lo", "unknown\n")],
            FIB_TRIE,
        );
        let readings = fixture.sample(Some(0));
        assert_eq!(readings.link.name.as_deref(), Some("eth0"));
        assert_eq!(readings.link.up, Some(true));
        assert_eq!(
            readings.link.address,
            Address::Known("10.0.2.15".to_string())
        );
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 10.0.2.15  LOAD"));
    }

    #[test]
    fn a_down_interface_says_so_and_an_up_one_with_no_lease_says_that() {
        let down = Fixture::with_net("0 0 0\n", MEMINFO, "0\n", &[("eth0", "down\n")], "");
        let readings = down.sample(Some(0));
        assert_eq!(readings.link.up, Some(false));
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 DOWN"));

        // Up with no address is a REAL state — a link with no lease — and it
        // is not the same claim as an interface nobody could name. The table
        // is PRESENT and holds only loopback, which is what makes this
        // "there is none" rather than "could not tell".
        let leaseless = Fixture::with_net(
            "0 0 0\n",
            MEMINFO,
            "0\n",
            &[("eth0", "up\n")],
            "  |-- 127.0.0.1\n     /32 host LOCAL\n",
        );
        let readings = leaseless.sample(Some(0));
        assert_eq!(readings.link.address, Address::Absent);
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 UP  LOAD"));

        // No routing table at all is neither of those: it is the question
        // going unanswered, and `?` is what the rest of this bar spells that
        // with.
        let blind = Fixture::with_net("0 0 0\n", MEMINFO, "0\n", &[("eth0", "up\n")], "");
        let readings = blind.sample(Some(0));
        assert_eq!(readings.link.address, Address::Unattributable);
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 UP ?  LOAD"));
    }

    #[test]
    fn the_sample_and_display_share_attempts_and_reuse_proc_storage() {
        let fixture = Fixture::with_net(
            "0.42 0.31 0.28\n",
            MEMINFO,
            "187245\n",
            &[("eth0", "up")],
            "",
        );
        std::fs::write(
            &fixture.netd_status,
            "eth0: connected, address 10.18.11.8 netmask 255.255.255.0\n",
        )
        .unwrap();
        let mut bytes = Vec::with_capacity(1024);
        let before = bytes.as_ptr();
        for attempts in 0..=3 {
            let admission = Alloc::new(attempts);
            let readings = Readings::sample(
                &admission,
                &mut bytes,
                &fixture.proc_root,
                &fixture.sys_root,
                &fixture.netd_status,
                &fixture.proc_root,
                Some(0),
            );
            assert_eq!(readings.load_centi, Some(42));
            assert_eq!(readings.link.name.is_some(), attempts >= 1);
            assert_eq!(
                matches!(readings.link.address, Address::Known(_)),
                attempts >= 2
            );
            let line = super::line(&admission, &Clock::Utc, &readings);
            if attempts < 3 {
                assert!(matches!(line, Err(allocation::FormatError::Allocation)));
            } else {
                assert!(line
                    .unwrap()
                    .text
                    .starts_with("NET eth0 10.18.11.8  LOAD 0.42"));
            }
        }
        assert_eq!(bytes.as_ptr(), before);
        let mut reported = Reported::default();
        assert!(reported
            .note(&Alloc::new(0), Some("paint".into()))
            .is_none());
        assert_eq!(
            reported
                .note(&Alloc::new(1), Some("paint".into()))
                .as_deref(),
            Some("paint")
        );
    }

    #[test]
    fn kernel_fallback_reuses_storage_and_diagnostics_charge_only_for_growth() {
        let fixture =
            Fixture::with_net("0.42 0.31 0.28", MEMINFO, "60", &[("eth0", "up")], FIB_TRIE);
        let mut bytes = Vec::new();
        assert!(proc_text(&Alloc::new(0), &fixture.proc_root, b"loadavg", &mut bytes).is_none());
        bytes.reserve(1024);
        let buffer = bytes.as_ptr();
        let name = std::ffi::OsStr::from_bytes(b"e\xff\xfe");
        std::fs::rename(
            fixture.sys_root.join("class/net/eth0"),
            fixture.sys_root.join("class/net").join(name),
        )
        .unwrap();
        for limit in 0..=2 {
            let readings = Readings::sample(
                &Alloc::new(limit),
                &mut bytes,
                &fixture.proc_root,
                &fixture.sys_root,
                &fixture.netd_status,
                &fixture.proc_root,
                Some(0),
            );
            assert_eq!(
                readings.link.name.as_deref(),
                (limit >= 1).then_some("e\u{fffd}\u{fffd}")
            );
            assert_eq!(
                matches!(readings.link.address, Address::Known(_)),
                limit == 2
            );
            assert_eq!(bytes.as_ptr(), buffer);
        }
        let mut reported = Reported {
            last: None,
            since_good: MAX_REPORTS - 1,
        };
        assert!(reported
            .note(&Alloc::new(0), Some(String::from("paint")))
            .is_none());
        assert_eq!(
            reported
                .note(&Alloc::new(1), Some(String::from("paint")))
                .as_deref(),
            Some("paint (silent until a paint succeeds)")
        );
        assert!(reported.last.is_none());
    }

    #[test]
    fn the_network_field_follows_the_connected_lease_on_a_multi_interface_host() {
        let fixture = Fixture::with_net(
            "0\n",
            MEMINFO,
            "0\n",
            &[
                ("eth0", "up"),
                ("lo", "unknown"),
                ("sit0", "down"),
                ("wlan0", "up"),
            ],
            "",
        );
        let status = |name, ip| {
            let next = fixture.netd_status.with_extension("new");
            std::fs::write(&next, format!("{name}: connected, address {ip} netmask 255.255.255.0 gateway 10.18.11.4 dns [10.18.11.4]\n")).unwrap();
            std::fs::rename(next, &fixture.netd_status).unwrap();
        };
        let sample = || line(&Clock::Utc, &fixture.sample(Some(0)));
        status("eth0", "10.18.11.8");
        assert!(sample().starts_with("NET eth0 10.18.11.8  LOAD"));
        std::fs::write(&fixture.netd_status,
            "eth0: connected, address 10.18.11.8 netmask 255.255.255.0 gateway 10.18.11.4 dns [10.18.11.4]; DHCP renewal failed: timed out; retrying before expiry\n").unwrap();
        assert!(sample().starts_with("NET eth0 10.18.11.8  LOAD"));
        status("wlan0", "192.168.1.7");
        assert!(sample().starts_with("NET wlan0 192.168.1.7  LOAD"));
        std::fs::write(fixture.sys_root.join("class/net/wlan0/operstate"), "down").unwrap();
        assert!(sample().starts_with("NET wlan0 DOWN  LOAD"));
        for (name, ip) in [
            ("gone0", "10.0.0.2"),
            ("eth0", "invalid"),
            ("../eth0", "10.0.0.2"),
        ] {
            status(name, ip);
            assert!(sample().starts_with("NET eth0 UP ?  LOAD"));
        }
        std::fs::write(
            &fixture.netd_status,
            "eth0: carrier detected; requesting DHCP lease\n",
        )
        .unwrap();
        assert!(sample().starts_with("NET eth0 UP ?  LOAD"));
    }

    #[test]
    fn a_second_interface_makes_the_address_unattributable() {
        // The dump says an address EXISTS, never whose it is. With two
        // interfaces the named one may not be the one holding the lease, and
        // `NET eth0 <eth1's address>` is a well-formed line that is wrong —
        // which for a status bar is worse than showing less.
        let two = Fixture::with_net(
            "0 0 0\n",
            MEMINFO,
            "0\n",
            &[("eth0", "up\n"), ("eth1", "up\n"), ("lo", "unknown\n")],
            FIB_TRIE,
        );
        let readings = two.sample(Some(0));
        assert_eq!(readings.link.name.as_deref(), Some("eth0"));
        assert_eq!(readings.link.address, Address::Unattributable);
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 UP ?  LOAD"));

        // The very same routing table IS attributable once there is only one
        // interface it could belong to.
        let one = Fixture::with_net(
            "0 0 0\n",
            MEMINFO,
            "0\n",
            &[("eth0", "up\n"), ("lo", "unknown\n")],
            FIB_TRIE,
        );
        let readings = one.sample(Some(0));
        assert_eq!(
            readings.link.address,
            Address::Known("10.0.2.15".to_string())
        );
    }

    #[test]
    fn an_operstate_that_is_not_an_answer_is_not_read_as_down() {
        // `unknown` is what a driver with no carrier reporting writes. Reading
        // it as DOWN would put that beside a working interface and hide its
        // address with it.
        for state in ["unknown", "dormant", "testing", "notpresent", "nonsense"] {
            assert_eq!(operational(state), None, "{state}");
        }
        assert_eq!(operational("up\n"), Some(true));
        assert_eq!(operational("down\n"), Some(false));
        assert_eq!(operational("lowerlayerdown\n"), Some(false));

        let unknown = Fixture::with_net(
            "0 0 0\n",
            MEMINFO,
            "0\n",
            &[("eth0", "unknown\n")],
            FIB_TRIE,
        );
        let readings = unknown.sample(Some(0));
        assert_eq!(readings.link.up, None);
        // The address still shows: an unknown link state is no reason to
        // withhold an address the routing table has.
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 10.0.2.15  LOAD"));

        // Named, but with no readable state and no address at all: `?`.
        let stateless = Fixture::with_net("0 0 0\n", MEMINFO, "0\n", &[], "");
        std::fs::create_dir_all(stateless.sys_root.join("class").join("net").join("eth0")).unwrap();
        let readings = stateless.sample(Some(0));
        assert_eq!(readings.link.name.as_deref(), Some("eth0"));
        assert_eq!(readings.link.up, None);
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 ?  LOAD"));
    }

    #[test]
    fn a_down_link_reports_down_rather_than_the_address_it_still_holds() {
        // A stale address on a link with no carrier is not somewhere to reach
        // this machine, so DOWN outranks it. Deliberate, and it would not be
        // held by any other test here.
        let down = Fixture::with_net("0 0 0\n", MEMINFO, "0\n", &[("eth0", "down\n")], FIB_TRIE);
        let readings = down.sample(Some(0));
        assert_eq!(
            readings.link.address,
            Address::Known("10.0.2.15".to_string())
        );
        assert!(line(&Clock::Utc, &readings).starts_with("NET eth0 DOWN  LOAD"));
    }

    #[test]
    fn the_fallback_prefers_an_ethernet_interface() {
        // Loopback is never it, a name beginning with `e` wins over one that
        // does not whatever the sort order, and the sort is what decides
        // between two of the same kind.
        let fixture = Fixture::with_net(
            "0 0 0\n",
            MEMINFO,
            "0\n",
            // `ap0` sorts BEFORE `eth0`, so picking the first name would
            // answer `ap0` — which is what makes this about the `e` rule
            // rather than about the sort.
            &[
                ("lo", "unknown\n"),
                ("wlan0", "up\n"),
                ("eth1", "up\n"),
                ("ap0", "up\n"),
                ("eth0", "up\n"),
            ],
            "",
        );
        assert_eq!(
            primary_interface(&UNLIMITED, &fixture.sys_root)
                .0
                .as_deref(),
            Some("eth0")
        );

        let no_ethernet = Fixture::with_net(
            "0 0 0\n",
            MEMINFO,
            "0\n",
            &[("lo", "unknown\n"), ("wlan0", "up\n")],
            "",
        );
        assert_eq!(
            primary_interface(&UNLIMITED, &no_ethernet.sys_root)
                .0
                .as_deref(),
            Some("wlan0")
        );

        let only_loopback =
            Fixture::with_net("0 0 0\n", MEMINFO, "0\n", &[("lo", "unknown\n")], "");
        assert_eq!(
            primary_interface(&UNLIMITED, &only_loopback.sys_root).0,
            None
        );
    }

    #[test]
    fn the_routing_table_gives_one_local_address_or_none() {
        assert_eq!(
            local_ipv4(&UNLIMITED, FIB_TRIE),
            Address::Known("10.0.2.15".to_string())
        );
        // Loopback is not this machine's address in any useful sense, and it
        // is present in every routing table, so it must not be the answer.
        assert_eq!(
            local_ipv4(&UNLIMITED, "  |-- 127.0.0.1\n     /32 host LOCAL\n"),
            Address::Absent
        );
        // Two different non-loopback locals: the table does not say which
        // interface owns which, so guessing would be showing the wrong one.
        let two = "  |-- 10.0.2.15\n     /32 host LOCAL\n  |-- 192.168.1.4\n     /32 host LOCAL\n";
        assert_eq!(local_ipv4(&UNLIMITED, two), Address::Unattributable);
        // A LOCAL leaf must not inherit the address of a line it is not
        // directly below. Here the `/24` in between is what a real dump has,
        // and without clearing the carry the malformed leaf below it would be
        // reported as 10.0.2.0 — a network address printed as this machine's.
        let stale = "  |-- 10.0.2.0\n     /24 link UNICAST\n     /32 host LOCAL\n";
        assert_eq!(local_ipv4(&UNLIMITED, stale), Address::Absent);
        // The prefix LENGTH is part of the pattern, not decoration: a
        // non-loopback `/8 host LOCAL` is not a host address.
        assert_eq!(
            local_ipv4(&UNLIMITED, "  |-- 10.0.0.0\n     /8 host LOCAL\n"),
            Address::Absent
        );
        // A `/32` that is not LOCAL is a route, not an address; and a LOCAL
        // leaf with no address line above it is a malformed dump, not a hit.
        assert_eq!(
            local_ipv4(&UNLIMITED, "  |-- 10.0.2.15\n     /32 host UNICAST\n"),
            Address::Absent
        );
        assert_eq!(
            local_ipv4(&UNLIMITED, "     /32 host LOCAL\n"),
            Address::Absent
        );
        assert_eq!(local_ipv4(&UNLIMITED, ""), Address::Absent);
    }

    #[test]
    fn a_missing_or_malformed_source_shows_a_question_mark_not_a_zero() {
        let empty = std::env::temp_dir().join(format!(
            "td-bar-absent-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let readings = Readings::sample(
            &UNLIMITED,
            &mut Vec::new(),
            &empty,
            &empty,
            &empty,
            &empty.join("missing"),
            None,
        );
        assert_eq!(readings, Readings::default());
        assert_eq!(
            line(&Clock::Utc, &readings),
            "NET ?  LOAD ?  TEMP ?  MEM ?  FREE ?  UP ?  CLOCK ?"
        );

        // Present but unparseable is the same answer, and each field fails on
        // its own: a garbled loadavg must not take the clock down with it.
        let fixture = Fixture::new("not-a-number\n", "MemTotal: elephants\n", "\n");
        let readings = fixture.sample(Some(0));
        assert_eq!(readings.load_centi, None);
        assert_eq!(readings.total_kb, None);
        assert_eq!(readings.used_kb, None);
        assert_eq!(readings.uptime_secs, None);
        assert_eq!(
            line(&Clock::Utc, &readings),
            "NET ?  LOAD ?  TEMP ?  MEM ?  FREE ?  UP ?  1970-01-01 00:00:00 UTC"
        );
    }

    #[test]
    fn memory_needs_both_halves_before_it_reports_either() {
        // MemAvailable absent: "used" is unanswerable, so the whole segment
        // is, rather than reporting a total beside a made-up used.
        let fixture = Fixture::new("0.00 0 0 1/1 1\n", "MemTotal:        1048576 kB\n", "0\n");
        let readings = fixture.sample(Some(0));
        assert_eq!(readings.total_kb, Some(1_048_576));
        assert_eq!(readings.used_kb, None);
        assert!(line(&Clock::Utc, &readings).contains("MEM ?"));
    }

    #[test]
    fn load_parses_the_first_field_at_two_decimals() {
        assert_eq!(parse_load_centi("0.42 0.31 0.28 2/517 9182"), Some(42));
        assert_eq!(parse_load_centi("12.07 0.31 0.28"), Some(1207));
        // Three decimals is not this file's format, but truncating beats
        // refusing: the extra digit changes nothing a bar shows.
        assert_eq!(parse_load_centi("1.234"), Some(123));
        // One decimal is not this file's format either, and padding it is
        // the right answer where truncating to `1.00` is a wrong one.
        assert_eq!(parse_load_centi("1.5"), Some(150));
        assert_eq!(parse_load_centi("2."), Some(200));
        assert_eq!(parse_load_centi("7 1 1"), Some(700));
        assert_eq!(parse_load_centi(""), None);
        assert_eq!(parse_load_centi("x.yz"), None);
    }

    #[test]
    fn meminfo_matches_a_whole_key_and_not_a_prefix() {
        // `MemTotal` must not be answered by `MemTotalSwap`, and the search
        // must reach a key that is not the first line.
        let text = "MemTotalSwap:   1 kB\nMemFree:  2 kB\nMemTotal:   4096 kB\n";
        assert_eq!(meminfo_kb(text, "MemTotal"), Some(4096));
        assert_eq!(meminfo_kb(text, "MemFree"), Some(2));
        assert_eq!(meminfo_kb(text, "MemAvailable"), None);
        // A line with no colon must not hide the fields below it.
        let ragged = "MemTotal:  4096 kB\nnonsense\nMemAvailable:  2048 kB\n";
        assert_eq!(meminfo_kb(ragged, "MemAvailable"), Some(2048));
    }

    #[test]
    fn bytes_and_uptime_render_in_the_units_a_person_reads() {
        let dir = crate::temp_dir::TempDir::new("td-bar-disk").unwrap();
        let root = dir.path();
        let sample = Readings::sample(&UNLIMITED, &mut Vec::new(), root, root, root, root, None);
        assert!(sample.available_disk_kib.is_some());
        let human_bytes = |kb| HumanBytes(kb).to_string();
        assert_eq!(DiskFree(Some(0)).to_string(), "0K");
        assert_eq!(human_bytes(0), "0K");
        assert_eq!(human_bytes(512), "512K");
        assert_eq!(human_bytes(1024), "1.0M");
        assert_eq!(human_bytes(1536), "1.5M");
        assert_eq!(human_bytes(8_039_384), "7.6G");
        assert_eq!(human_bytes(1024 * 1024 * 1024), "1.0T");
        // Recomputed independently rather than read off the implementation:
        // u64::MAX kB IS 17179869183.9T, and a `u64` tenths multiply used to
        // print a tenth of that with no sign that anything had clamped.
        assert_eq!(human_bytes(u64::MAX), "17179869183.9T");

        assert_eq!(Uptime(0).to_string(), "00:00");
        assert_eq!(Uptime(59).to_string(), "00:00");
        assert_eq!(Uptime(60).to_string(), "00:01");
        assert_eq!(Uptime(3600).to_string(), "01:00");
        assert_eq!(Uptime(86_400).to_string(), "1D 00:00");
        assert_eq!(Uptime(187_245).to_string(), "2D 04:00");
    }

    #[test]
    fn a_workspace_number_writes_itself_into_a_borrowed_buffer() {
        // The whole `u8` range, not just the nine workspaces there are: the
        // cell's WIDTH is this string's length, so a number that wrote more
        // digits than it measured would draw its own label over its neighbour.
        for number in 0..=u8::MAX {
            let mut buffer = [0u8; 3];
            let written = decimal(number, &mut buffer).to_string();
            assert_eq!(written, format!("{number}"), "{number} is written wrong");
            assert_eq!(
                desk_width(number),
                written.len() * CELL_WIDTH + DESK_PAD * 2
            );
        }
        // One buffer serves every cell in a paint, so a SHORTER number after a
        // longer one must not carry the longer one's leading digits.
        let mut buffer = [0u8; 3];
        assert_eq!(decimal(255, &mut buffer), "255");
        assert_eq!(decimal(7, &mut buffer), "7");
    }

    #[test]
    fn the_strip_names_every_occupied_workspace_and_the_one_being_looked_at() {
        // An EMPTY active workspace is the case this exists for: switching to
        // one leaves a bare screen, and without its number on the strip the
        // operator has no way to tell that from the workspace they left.
        assert_eq!(desks(Vec::new(), 4, None), [4]);
        assert_eq!(desks(vec![1, 3], 4, None), [1, 3, 4]);
        // Sorted whatever the active one is, and named ONCE when it holds
        // windows of its own — it is in both lists and is one place on screen.
        assert_eq!(desks(vec![2, 9], 5, None), [2, 5, 9]);
        assert_eq!(desks(vec![1, 2, 3], 2, None), [1, 2, 3]);
    }

    #[test]
    fn the_strip_carries_a_spare_workspace_to_drag_onto() {
        // The ordinary machine: one workspace in use, and a second named so
        // there is somewhere to drop a window that is not where it already is.
        assert_eq!(desks(vec![1], 1, Some(2)), [1, 2]);
        // Merged in ORDER rather than appended: a spare filling a gap belongs
        // where its number puts it, or the strip would read 1 3 2.
        assert_eq!(desks(vec![1, 3], 1, Some(2)), [1, 2, 3]);
        // Deduplicated like the active one, so a spare that somehow names a
        // workspace already on the strip is still one cell.
        assert_eq!(desks(vec![1, 2], 1, Some(2)), [1, 2]);
        // No spare is the strip as it was: nine workspaces deep, there is none
        // to offer and the bar says so by not growing.
        assert_eq!(desks(vec![1, 2], 1, None), [1, 2]);
    }

    #[test]
    fn a_point_on_the_strip_names_the_workspace_under_it() {
        let desks = [1u8, 2, 3];
        // Every cell answers over its own span, and the walk that places them
        // is the one `paint` draws with. The first starts after the button,
        // which names no workspace.
        assert_eq!(desk_at(&desks, 0, 0), None);
        assert_eq!(desk_at(&desks, LAUNCHER_WIDTH - 1, BAR_HEIGHT - 1), None);
        let mut left = LAUNCHER_WIDTH;
        for number in desks {
            let width = desk_width(number);
            assert_eq!(desk_at(&desks, left, 0), Some(number), "cell {number} left");
            assert_eq!(
                desk_at(&desks, left + width - 1, BAR_HEIGHT - 1),
                Some(number),
                "cell {number} right"
            );
            assert_eq!(desk_cell(&desks, number), Some((left, width)));
            left += width;
        }
        // Past the last cell is the status line, which names no workspace: a
        // release there is a cancelled drag rather than a move to whichever
        // number happened to be drawn last.
        assert_eq!(desk_at(&desks, left, 0), None);
        // Below the bar is a window, however far right or left.
        assert_eq!(desk_at(&desks, 0, BAR_HEIGHT), None);
        assert_eq!(desk_cell(&desks, 9), None);
    }

    #[test]
    fn the_active_workspace_is_the_strips_own_colours_exchanged() {
        let (width, height) = (400usize, BAR_HEIGHT);
        let stride = width * 4;
        // The SAME cell either way round. Comparing two different workspaces
        // would compare two different glyphs, which are not each other's
        // inverse and never could be.
        let cell_one = |active: u8| {
            let mut frame = vec![0u8; stride * height];
            paint(
                &mut frame,
                width,
                height,
                stride,
                &Text::default(),
                &[1, 2],
                active,
                false,
                None,
                "",
            );
            let (mut ink, mut background) = (0usize, 0usize);
            for y in 0..BAR_HEIGHT {
                for x in LAUNCHER_WIDTH..LAUNCHER_WIDTH + desk_width(1) {
                    match frame.get(y * stride + x * 4..y * stride + x * 4 + 4) {
                        Some(pixel) if pixel == INK => ink += 1,
                        Some(pixel) if pixel == BACKGROUND => background += 1,
                        _ => {}
                    }
                }
            }
            (ink, background)
        };
        // Idle, the cell is a number on the strip: mostly background, some
        // ink. Active, it is those two counts SWAPPED — a block of ink with
        // the number cut out of it — which is what makes "you are here"
        // readable without a third colour or a glyph beside the number.
        let idle = cell_one(2);
        let live = cell_one(1);
        assert!(
            idle.0 > 0 && idle.1 > idle.0,
            "1 is not a number on the strip"
        );
        assert!(
            live.1 > 0 && live.0 > live.1,
            "the active cell is not a block"
        );
        assert_eq!(
            idle,
            (live.1, live.0),
            "the cell is not one picture and its inverse"
        );
    }

    #[test]
    fn the_status_line_starts_after_the_workspaces_and_is_cut_before_reaching_them() {
        let (width, height) = (400usize, BAR_HEIGHT);
        let stride = width * 4;
        let ink_left = |desks: &[u8], text: &str| {
            let mut frame = vec![0u8; stride * height];
            paint(
                &mut frame,
                width,
                height,
                stride,
                &Text::default(),
                desks,
                0,
                false,
                None,
                text,
            );
            // `position`, not the iterator method whose name is also a shell
            // command: this file is `include_str!`'d into the td-compositor
            // recipe, so its text is scanned as a bootstrap step's. Scanned
            // from the button's right edge, so the index it answers is the
            // column less `LAUNCHER_WIDTH`.
            (LAUNCHER_WIDTH..width)
                .position(|x| {
                    (0..BAR_HEIGHT).any(|y| {
                        frame.get(y * stride + x * 4..y * stride + x * 4 + 4) == Some(&INK[..])
                    })
                })
                .map(|x| x + LAUNCHER_WIDTH)
        };
        // Active 0 is no workspace, so every cell here is a plain number and
        // the leftmost ink after the button is the FIRST one — which is what
        // says the strip starts with the workspaces rather than with the
        // status line. Each plus its glyph's own bearing: Unifont's
        // columns, not the cell's.
        let font = crate::font::pinned().unwrap();
        let bearing = |character: char| {
            let index = font.index(character);
            (0..CELL_WIDTH)
                .position(|x| (0..CELL_HEIGHT).any(|y| font.pixel(index, x, y)))
                .unwrap()
        };
        assert_eq!(
            ink_left(&[], "LOAD 0.42"),
            Some(LAUNCHER_WIDTH + TEXT_LEFT + bearing('L'))
        );
        assert_eq!(
            ink_left(&[7], "LOAD 0.42"),
            Some(LAUNCHER_WIDTH + label_inset(desk_width(7), "7") + bearing('7'))
        );

        // The number is CENTRED in its cell, air equal either side: off-centre
        // is what an inverted cell, a block of ink around it, makes visible.
        let mut alone = vec![0u8; stride * height];
        paint(
            &mut alone,
            width,
            height,
            stride,
            &Text::default(),
            &[7],
            0,
            false,
            None,
            "",
        );
        let inked: Vec<usize> = (0..desk_width(7))
            .filter(|x| {
                let x = x + LAUNCHER_WIDTH;
                (0..BAR_HEIGHT).any(|y| {
                    alone.get(y * stride + x * 4..y * stride + x * 4 + 4) == Some(&INK[..])
                })
            })
            .collect();
        let (first, last) = (inked.first().copied(), inked.last().copied());
        assert_eq!(
            first,
            last.map(|last| desk_width(7).saturating_sub(last).saturating_sub(1)),
            "the number is not centred in its cell: {first:?}..{last:?} of {}",
            desk_width(7)
        );

        // And the status is clipped to what they leave rather than drawn over
        // them: a line long enough to reach a cell loses its own end, not the
        // one thing on the strip that says where the operator is. Asserted as
        // the cell's pixels being exactly what NO status line leaves, for the
        // cell both ways round. Idle is the sensitive one — ink landing on
        // background is a change at every pixel it touches — while inside the
        // ACTIVE cell most of an overdraw is ink on ink and only the digit
        // could show it, which is why one of the two would not do.
        let narrow = 64usize;
        let cell_pixels = |active: u8, text: &str| {
            let mut frame = vec![0u8; stride * height];
            paint(
                &mut frame,
                narrow,
                height,
                stride,
                &Text::default(),
                &[1],
                active,
                false,
                None,
                text,
            );
            let mut pixels = Vec::new();
            for y in 0..BAR_HEIGHT {
                for x in LAUNCHER_WIDTH..LAUNCHER_WIDTH + desk_width(1) {
                    pixels.push(
                        frame
                            .get(y * stride + x * 4..y * stride + x * 4 + 4)
                            .map(<[u8]>::to_vec),
                    );
                }
            }
            pixels
        };
        for active in [0u8, 1] {
            assert_eq!(
                cell_pixels(active, ""),
                cell_pixels(active, &"X".repeat(narrow)),
                "the status line reached the workspace cell (active {active})"
            );
        }
    }

    #[test]
    fn a_repeated_failure_is_reported_once_and_a_returning_one_again() {
        let mut reported = Reported::default();
        assert_eq!(
            reported
                .note(&UNLIMITED, Some("no framebuffer".to_string()))
                .as_deref(),
            Some("no framebuffer")
        );
        assert_eq!(
            reported.note(&UNLIMITED, Some("no framebuffer".to_string())),
            None
        );
        assert_eq!(
            reported.note(&UNLIMITED, Some("no framebuffer".to_string())),
            None
        );
        // A different fault is news even while the first is unresolved.
        assert_eq!(
            reported
                .note(&UNLIMITED, Some("short write".to_string()))
                .as_deref(),
            Some("short write")
        );
        assert_eq!(
            reported.note(&UNLIMITED, Some("short write".to_string())),
            None
        );
        assert_eq!(reported.note(&UNLIMITED, None), None);
        assert_eq!(
            reported
                .note(&UNLIMITED, Some("short write".to_string()))
                .as_deref(),
            Some("short write")
        );
    }

    #[test]
    fn alternating_failures_go_quiet_rather_than_reporting_forever() {
        // Deduplication alone does not bound this: each of these is a fresh
        // error to a record that remembers only the last, so without the cap
        // it is a line per tick for as long as the fault flaps.
        let mut reported = Reported::default();
        let mut lines = 0usize;
        for turn in 0..50 {
            let error = if turn % 2 == 0 {
                "odd write"
            } else {
                "even write"
            };
            if reported.note(&UNLIMITED, Some(error.to_string())).is_some() {
                lines = lines.saturating_add(1);
            }
        }
        assert_eq!(lines, MAX_REPORTS, "{lines} lines for one flapping fault");
        // And a good paint re-arms it, so a fault that flaps again later is
        // not silent for the life of the session.
        assert_eq!(reported.note(&UNLIMITED, None), None);
        assert!(reported
            .note(&UNLIMITED, Some("odd write".to_string()))
            .is_some());
    }

    #[test]
    fn the_sampler_reports_a_failure_once_and_names_it_again_after_a_good_paint() {
        // The WIRING, not the record: deleting the reset or the dedupe inside
        // `tick` leaves `Reported`'s own tests green, because nothing else
        // calls it.
        let path = std::env::temp_dir().join(format!(
            "td-bar-tick-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let framebuffer =
            crate::framebuffer::Framebuffer::test_file(&path, 320, 200, 320 * 4).unwrap();
        let runtime = Mutex::new(crate::runtime::Runtime::new(framebuffer));
        let fixture = Fixture::new("0.42 0.31 0.28 2/517 9182\n", MEMINFO, "187245.31 91.2\n");
        let mut reported = Reported::default();
        // Each tick gets its own second, or the line would not change and no
        // paint would be attempted at all.
        let mut at = 1_770_000_000u64;
        let mut next = |reported: &mut Reported| {
            at = at.saturating_add(1);
            tick(
                &UNLIMITED,
                &runtime,
                fixture.sample(Some(at)),
                &Clock::Utc,
                reported,
            )
        };

        assert_eq!(
            next(&mut reported),
            Tick::Continue(None),
            "a good paint says nothing"
        );

        runtime.lock().unwrap().fail_next_repaint();
        let Tick::Continue(Some(first)) = next(&mut reported) else {
            panic!("the first failure was not reported");
        };
        assert!(first.contains("injected framebuffer paint failure"));

        // Same fault again: reported once, not once a second.
        runtime.lock().unwrap().fail_next_repaint();
        assert_eq!(next(&mut reported), Tick::Continue(None));

        // It paints, and then fails the same way again — which is news.
        assert_eq!(next(&mut reported), Tick::Continue(None));
        runtime.lock().unwrap().fail_next_repaint();
        assert!(matches!(next(&mut reported), Tick::Continue(Some(_))));

        let _ = std::fs::remove_file(&path);
    }

    /// The tick reads the runtime's audio reading into the line it
    /// publishes, so the field shows what the audio threads last read.
    #[test]
    fn the_sampler_publishes_the_runtimes_audio_reading() {
        let dir = crate::temp_dir::TempDir::new("td-bar-audio").unwrap();
        let framebuffer =
            crate::framebuffer::Framebuffer::test_file(&dir.path().join("fb"), 320, 200, 320 * 4)
                .unwrap();
        let runtime = Mutex::new(crate::runtime::Runtime::new(framebuffer));
        let (keys, _queued) = std::sync::mpsc::sync_channel(1);
        let level = crate::audio::Reading::Level {
            percent: 45,
            muted: false,
        };
        {
            let mut runtime = runtime.lock().unwrap();
            runtime.enable_audio(keys);
            runtime.audio_reading(level);
        }
        let fixture = Fixture::new("0.42 0.31 0.28 2/517 9182\n", MEMINFO, "187245.31 91.2\n");
        let mut reported = Reported::default();
        assert_eq!(
            tick(
                &UNLIMITED,
                &runtime,
                fixture.sample(Some(0)),
                &Clock::Utc,
                &mut reported
            ),
            Tick::Continue(None)
        );
        let mut expected = fixture.sample(Some(0));
        expected.audio = Some(level);
        let expected = super::line(&UNLIMITED, &Clock::Utc, &expected).unwrap();
        assert_eq!(
            expected.audio.clone().map(|span| &expected.text[span]),
            Some("VOL 45%")
        );
        let mut runtime = runtime.lock().unwrap();
        runtime.fail_next_repaint();
        // Identical to what the tick published, its field's place included,
        // so no paint is attempted.
        assert!(runtime.set_bar_status(expected).is_ok());
    }

    #[test]
    fn the_sampler_publishes_the_selected_clock_to_the_runtime() {
        let path = std::env::temp_dir().join(format!(
            "td-bar-clock-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed),
        ));
        let framebuffer =
            crate::framebuffer::Framebuffer::test_file(&path, 320, 200, 320 * 4).unwrap();
        let runtime = Mutex::new(crate::runtime::Runtime::new(framebuffer));
        let fixture = Fixture::new("0.42 0.31 0.28 2/517 9182\n", MEMINFO, "187245.31 91.2\n");
        let clock = Clock::Local {
            name: "Asia/Tokyo".into(),
            zone: crate::timezone::Zone::parse(&crate::timezone::fixture(
                &[],
                &[(0, false, "UTC")],
                "JST-9",
            ))
            .unwrap(),
        };
        let mut reported = Reported::default();
        assert_eq!(
            tick(
                &UNLIMITED,
                &runtime,
                fixture.sample(Some(0)),
                &clock,
                &mut reported
            ),
            Tick::Continue(None)
        );
        let expected = line(&clock, &fixture.sample(Some(0)));
        let mut runtime = runtime.lock().unwrap();
        runtime.fail_next_repaint();
        // An identical published line requires no paint. A UTC line from the
        // sampler would instead consume this fault and fail the assertion.
        assert!(runtime.set_status(expected).is_ok());
        assert!(runtime.set_status("different".into()).is_err());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_line_uses_the_selected_clock_and_keeps_other_fields_on_failure() {
        let zone = crate::timezone::Zone::parse(&crate::timezone::fixture(
            &[],
            &[(0, false, "UTC")],
            "JST-9",
        ))
        .unwrap();
        let readings = Readings {
            epoch_secs: Some(0),
            load_centi: Some(42),
            ..Readings::default()
        };
        let tokyo = Clock::Local {
            name: "Asia/Tokyo".into(),
            zone,
        };
        assert_eq!(
            zone_report(&tokyo),
            "\ntd-compositor: clock zone Asia/Tokyo\n"
        );
        assert_eq!(
            zone_report(&Clock::Utc),
            "\ntd-compositor: clock zone none\n"
        );
        assert_eq!(
            zone_report(&Clock::Unavailable),
            "\ntd-compositor: clock zone unavailable\n"
        );
        let local = line(&tokyo, &readings);
        assert!(local.ends_with("1970-01-01 09:00:00 UTC+09:00"));
        let unavailable = line(&Clock::Unavailable, &readings);
        assert!(unavailable.contains("LOAD 0.42"));
        assert!(unavailable.ends_with("CLOCK ?"));
    }

    #[test]
    fn every_character_the_line_can_spell_is_in_the_font() {
        // The decimal point is the one that mattered: an unmapped byte drew a
        // glyph shaped like `?`, which is exactly what this line prints for a
        // reading it could not take — so `LOAD 0.42` and `LOAD ?` looked the
        // same. Both a full line and an all-failed one are checked, since the
        // failure marker is a character of the vocabulary too.
        let full = line(
            &Clock::Utc,
            &Readings {
                load_centi: Some(1_234),
                temperature: CpuTemperature(Some(-12)),
                battery: Battery::Percent(100),
                used_kb: Some(2_800_000),
                available_disk_kib: Some(2 * 1024 * 1024),
                total_kb: Some(8_039_384),
                uptime_secs: Some(187_245),
                epoch_secs: Some(1_770_000_000),
                link: Link {
                    name: Some("eth0".to_string()),
                    up: Some(true),
                    address: Address::Known("10.0.2.15".to_string()),
                },
                audio: Some(crate::audio::Reading::Level {
                    percent: 100,
                    muted: false,
                }),
                update: None,
                room: None,
            },
        );
        let failed = line(&Clock::Utc, &Readings::default());
        assert!(full.contains("  FREE 2.0G  "));
        assert!(failed.contains("  FREE ?  "));
        // The audio field's other two forms, and the notices a volume key
        // leaves, which the bar draws in the line's place.
        let mut audio = Vec::new();
        for reading in [
            crate::audio::Reading::Level {
                percent: 45,
                muted: true,
            },
            crate::audio::Reading::Unavailable,
            crate::audio::Reading::Level {
                percent: 45,
                muted: false,
            },
        ] {
            audio.push(line(
                &Clock::Utc,
                &Readings {
                    audio: Some(reading),
                    ..Readings::default()
                },
            ));
            audio.push(reading.notice().to_string());
        }
        // `DOWN` spells a `W` that neither of the others does, and the
        // interface NAME is a kernel-supplied string: `dev_valid_name`
        // forbids only `/`, `:` and whitespace, so a name is not guaranteed
        // to be spellable and this is what would say so.
        let down = line(
            &Clock::Utc,
            &Readings {
                link: Link {
                    name: Some("br-1a2b3c".to_string()),
                    up: Some(false),
                    address: Address::Absent,
                },
                ..Readings::default()
            },
        );
        let fixed = [full.as_str(), failed.as_str(), down.as_str()];
        for text in fixed.into_iter().chain(audio.iter().map(String::as_str)) {
            for character in text.chars() {
                assert!(
                    crate::text::covered(character),
                    "{character:?} in {text:?} has no glyph"
                );
            }
        }
        assert!(full.contains('.') && failed.contains('?') && down.contains("DOWN"));
        assert!(full.contains("VOL 100%") && audio.concat().contains("NO AUDIO"));
    }

    /// Everything a wide bar shows, as long as it gets on an ordinary laptop.
    fn full_readings() -> Readings {
        Readings {
            load_centi: Some(1_234),
            temperature: CpuTemperature(Some(55)),
            battery: Battery::Percent(100),
            used_kb: Some(12 * 1024 * 1024),
            total_kb: Some(31 * 1024 * 1024),
            available_disk_kib: Some(100 * 1024 * 1024),
            uptime_secs: Some(187_245),
            epoch_secs: Some(0),
            link: Link {
                name: Some("wlan0".to_string()),
                up: Some(true),
                address: Address::Known("192.168.100.42".to_string()),
            },
            audio: Some(crate::audio::Reading::Level {
                percent: 45,
                muted: false,
            }),
            update: None,
            room: None,
        }
    }

    /// An update that reboots by itself, building for 41:07.
    fn building() -> Option<Update> {
        let records = crate::update_status::tests::Records::new();
        records.job("building", 1_000, true, 0);
        records.sample(&mut Watch::default(), Some(3_467), Instant::now())
    }

    /// Beside an update whole fields give way, one at a time and in one
    /// order; the state, the volume and the clock are never among them, and
    /// the volume is found where it is drawn. Without an update no field
    /// goes, however little room there is.
    #[test]
    fn readings_give_way_to_an_update_field_by_field() {
        let tail = "VOL 45%  1970-01-01 00:00:00 UTC";
        let net = "NET wlan0 192.168.100.42  BAT 100%  ";
        let plain =
            format!("{net}LOAD 12.34  TEMP 55°C  MEM 12.0G/31.0G  FREE 100.0G  UP 2D 04:00  ");
        let mut readings = full_readings();
        for room in [None, Some(0), Some(300), Some(5_000)] {
            readings.room = room;
            assert_eq!(line(&Clock::Utc, &readings), format!("{plain}{tail}"));
        }
        readings.update = building();
        let update = "UPDATE BUILDING 41:07, WILL REBOOT  ";
        readings.room = None;
        assert_eq!(
            line(&Clock::Utc, &readings),
            format!("{update}{plain}{tail}")
        );
        let steps = [
            format!("{update}{plain}"),
            format!("{update}{net}LOAD 12.34  TEMP 55°C  MEM 12.0G/31.0G  FREE 100.0G  "),
            format!("{update}{net}LOAD 12.34  TEMP 55°C  MEM 12.0G/31.0G  "),
            format!("{update}{net}LOAD 12.34  MEM 12.0G/31.0G  "),
            format!("{update}{net}MEM 12.0G/31.0G  "),
            format!("{update}{net}"),
            format!("{update}BAT 100%  "),
            "UPDATE BUILDING 41:07  BAT 100%  ".to_string(),
            "UPDATE BUILDING 41:07  ".to_string(),
        ];
        let mut above = usize::MAX;
        for step in &steps {
            let shown = format!("{step}{tail}");
            let width = Text::width(&shown);
            // Its own width is enough, and it stays until the next one fits.
            for room in [width, above.saturating_sub(1)] {
                readings.room = Some(room);
                let status = super::line(&UNLIMITED, &Clock::Utc, &readings).unwrap();
                assert_eq!(status.text, shown, "{room}");
                assert_eq!(&status.text[status.audio.unwrap()], "VOL 45%");
            }
            above = width;
        }
        // Less than the least is clipped at the right.
        readings.room = Some(0);
        assert_eq!(
            line(&Clock::Utc, &readings),
            format!("UPDATE BUILDING 41:07  {tail}")
        );
        // An ordinary small output, 1024 pixels beside two workspaces.
        readings.room = Some(1024 - status_left(&[1, 2], None));
        assert_eq!(line(&Clock::Utc, &readings), format!("{update}{net}{tail}"));
    }

    /// The sampler fits the line to the runtime's own output, beside its
    /// workspaces.
    #[test]
    fn the_sampler_fits_an_update_to_the_output() {
        let dir = crate::temp_dir::TempDir::new("td-bar-room").unwrap();
        let framebuffer =
            crate::framebuffer::Framebuffer::test_file(&dir.path().join("fb"), 640, 200, 640 * 4)
                .unwrap();
        let runtime = Mutex::new(crate::runtime::Runtime::new(framebuffer));
        let room = runtime.lock().unwrap().bar_room();
        assert_eq!(room, 640 - status_left(&[1, 2], None));
        let mut readings = full_readings();
        readings.audio = None;
        readings.update = building();
        let sent = readings.clone();
        assert_eq!(
            tick(
                &UNLIMITED,
                &runtime,
                sent,
                &Clock::Utc,
                &mut Reported::default()
            ),
            Tick::Continue(None)
        );
        readings.room = Some(room);
        let expected = super::line(&UNLIMITED, &Clock::Utc, &readings).unwrap();
        assert!(Text::width(&expected.text) <= room);
        assert!(expected.text.starts_with("UPDATE BUILDING 41:07"));
        let mut runtime = runtime.lock().unwrap();
        runtime.fail_next_repaint();
        // Identical to what the tick published, so no paint is attempted.
        assert!(runtime.set_bar_status(expected).is_ok());
    }

    /// The audio field sits just before the clock, which keeps the right
    /// edge, in each of its three forms; with no audio thread it is absent
    /// and the line is what it was.
    #[test]
    fn the_audio_field_comes_before_the_clock() {
        let with = |audio| {
            line(
                &Clock::Utc,
                &Readings {
                    uptime_secs: Some(60),
                    epoch_secs: Some(0),
                    battery: Battery::Percent(75),
                    audio,
                    ..Readings::default()
                },
            )
        };
        let clock = "1970-01-01 00:00:00 UTC";
        for (audio, field) in [
            (
                Some(crate::audio::Reading::Level {
                    percent: 45,
                    muted: false,
                }),
                "UP 00:01  VOL 45%  ",
            ),
            (
                Some(crate::audio::Reading::Level {
                    percent: 45,
                    muted: true,
                }),
                "UP 00:01  MUTE  ",
            ),
            (
                Some(crate::audio::Reading::Unavailable),
                "UP 00:01  NO AUDIO  ",
            ),
            (None, "UP 00:01  "),
        ] {
            let shown = with(audio);
            assert!(
                shown.ends_with(&format!("{field}{clock}")),
                "{audio:?}: {shown}"
            );
        }
    }

    /// The audio field's span is its own text in each form, the gap after
    /// it left out; with no audio thread there is none.
    #[test]
    fn the_audio_fields_span_is_its_text() {
        let status = |audio| {
            super::line(
                &UNLIMITED,
                &Clock::Utc,
                &Readings {
                    uptime_secs: Some(60),
                    epoch_secs: Some(0),
                    audio,
                    ..Readings::default()
                },
            )
            .unwrap()
        };
        for (audio, field) in [
            (
                crate::audio::Reading::Level {
                    percent: 100,
                    muted: false,
                },
                "VOL 100%",
            ),
            (
                crate::audio::Reading::Level {
                    percent: 5,
                    muted: true,
                },
                "MUTE",
            ),
            (crate::audio::Reading::Unavailable, "NO AUDIO"),
        ] {
            let shown = status(Some(audio));
            let span = shown.audio.clone().unwrap();
            assert_eq!(&shown.text[span.clone()], field);
            assert_eq!(&shown.text[span.end..span.end + 2], "  ");
            assert_eq!(&shown.text[span.start - 2..span.start], "  ");
        }
        assert_eq!(status(None).audio, None);
    }

    /// The hit test finds the field where `paint` draws the line: after
    /// the workspaces, and after a pending launch's cell when there is one.
    #[test]
    fn the_audio_field_is_hit_where_it_is_drawn() {
        let desks = [1u8, 2];
        let strip = LAUNCHER_WIDTH + desk_width(1) + desk_width(2);
        assert_eq!(status_left(&desks, None), strip + TEXT_LEFT);
        let launch = "FIREFOX STARTING 0:01";
        assert_eq!(
            status_left(&desks, Some(launch)),
            strip + TEXT_LEFT + Text::width(launch) + LAUNCH_PAD * 2 + TEXT_LEFT
        );
        let text = "UP 00:01  VOL 45%  1970-01-01 00:00:00 UTC";
        let span = 10..17;
        for launch in [None, Some(launch)] {
            let start = status_left(&desks, launch) + Text::width("UP 00:01  ");
            let end = start + Text::width("VOL 45%");
            let hit = |x| audio_at(&desks, launch, text, &span, x, BAR_HEIGHT / 2);
            assert!(!hit(start - 1) && hit(start) && hit(end - 1) && !hit(end));
            assert!(!audio_at(&desks, launch, text, &span, start, BAR_HEIGHT));
        }
        // Text before the field is measured in cells, not bytes: `É` is
        // two bytes and one cell.
        let multibyte = "É  VOL 45%  1970-01-01 00:00:00 UTC";
        let start = status_left(&desks, None) + Text::width("É  ");
        let hit = |x| audio_at(&desks, None, multibyte, &(4..11), x, 0);
        assert!(!hit(start - 1) && hit(start));
        // A span the text does not hold hits nothing.
        assert!(!audio_at(&desks, None, "UP", &span, 0, 0));
    }

    #[test]
    fn a_pending_launch_is_an_inverted_cell_before_the_status_line() {
        let launch = "FIREFOX STARTING 0:01";
        let at = LAUNCHER_WIDTH + desk_width(1) + TEXT_LEFT;
        let cell_width = Text::width(launch) + LAUNCH_PAD * 2;
        let render = |width: usize| {
            let stride = width * 4;
            let mut frame = vec![0u8; stride * BAR_HEIGHT];
            paint(
                &mut frame,
                width,
                BAR_HEIGHT,
                stride,
                &Text::default(),
                &[1],
                0,
                false,
                Some(launch),
                "LOAD 0.42",
            );
            frame
        };
        let width = 640usize;
        let frame = render(width);
        let pixel = |frame: &[u8], width: usize, x: usize, y: usize| {
            frame
                .get(y * width * 4 + x * 4..y * width * 4 + x * 4 + 4)
                .map(<[u8]>::to_vec)
        };
        // Its top row is the cell's own ink, with the strip's ground either
        // side.
        for x in at..at + cell_width {
            assert_eq!(pixel(&frame, width, x, 0), Some(INK.to_vec()), "{x}");
        }
        assert_eq!(pixel(&frame, width, at - 1, 0), Some(BACKGROUND.to_vec()));
        assert_eq!(
            pixel(&frame, width, at + cell_width, 0),
            Some(BACKGROUND.to_vec())
        );
        // The status line starts after it, as it starts after the cells.
        let font = crate::font::pinned().unwrap();
        let index = font.index('L');
        let bearing = (0..CELL_WIDTH)
            .position(|x| (0..CELL_HEIGHT).any(|y| font.pixel(index, x, y)))
            .unwrap();
        let after = at + cell_width;
        let first = (after..width)
            .position(|x| (0..BAR_HEIGHT).any(|y| pixel(&frame, width, x, y) == Some(INK.to_vec())))
            .map(|x| x + after);
        assert_eq!(first, Some(after + TEXT_LEFT + bearing));
        // An output too narrow for it clips it at the edge.
        let narrow = at + 10;
        let clipped = render(narrow);
        assert_eq!(pixel(&clipped, narrow, narrow - 1, 0), Some(INK.to_vec()));
    }

    #[test]
    fn the_strip_paints_only_its_own_rows() {
        let (width, height) = (400usize, 200usize);
        let stride = width * 4;
        let mut frame = vec![0u8; stride * height];
        paint(
            &mut frame,
            width,
            height,
            stride,
            &Text::default(),
            &[1, 2],
            1,
            false,
            None,
            "LOAD 0.42",
        );
        for y in 0..height {
            for x in 0..width {
                let offset = y * stride + x * 4;
                let Some(pixel) = frame.get(offset..offset + 4) else {
                    continue;
                };
                if pixel.iter().any(|byte| *byte != 0) {
                    assert!(y < BAR_HEIGHT, "painted row {y} below the bar");
                }
            }
        }
        // And it fills its rows rather than leaving the desktop showing
        // between glyphs.
        assert!(frame
            .get(..stride)
            .is_some_and(|row| row.iter().any(|byte| *byte != 0)));

        // The text sits WHOLLY inside the band, which "only its own rows"
        // does not say: the text's clip rect IS the band, so a `TEXT_TOP`
        // that cut every glyph in half would clip rather than overflow and
        // nothing above would notice. Asserted as the bar's ink rows being
        // the rows the same line inks drawn unclipped at `TEXT_TOP`.
        //
        // Scanned from where the STATUS starts, since the active workspace's
        // cell is a block of the same ink filling the band's full height.
        let text_left = LAUNCHER_WIDTH + desk_width(1) + desk_width(2) + TEXT_LEFT;
        let rows: Vec<usize> = (0..height)
            .filter(|y| {
                (text_left..width).any(|x| {
                    let offset = y * stride + x * 4;
                    frame.get(offset..offset + 4) == Some(&INK[..])
                })
            })
            .collect();
        let mut free = vec![0u8; stride * height];
        Text::default().draw(
            &mut free,
            width,
            height,
            stride,
            (text_left, TEXT_TOP),
            "LOAD 0.42",
            (INK, BACKGROUND),
            (0, 0, width, height),
        );
        let unclipped: Vec<usize> = (0..height)
            .filter(|y| {
                (text_left..width).any(|x| {
                    let offset = y * stride + x * 4;
                    free.get(offset..offset + 4) == Some(&INK[..])
                })
            })
            .collect();
        assert!(!rows.is_empty());
        assert_eq!(rows, unclipped, "the text is clipped inside its own band");
        const { assert!(TEXT_TOP + CELL_HEIGHT <= BAR_HEIGHT) };
    }

    #[test]
    fn an_output_shorter_than_the_bar_still_clips() {
        // The band is 24 rows and the output is 8, so every clip in the path
        // has to hold. The buffer carries rows the output does not, which is
        // what makes "clips" observable: a length assertion could not fail.
        let (width, height, guard) = (64usize, 8usize, 4usize);
        let stride = width * 4;
        let mut frame = vec![0u8; stride * (height + guard)];
        paint(
            &mut frame,
            width,
            height,
            stride,
            &Text::default(),
            &[1],
            1,
            false,
            None,
            "LOAD 0.42  MEM 2.7G/7.7G",
        );
        assert!(frame
            .get(stride * height..)
            .is_some_and(|rows| rows.iter().all(|byte| *byte == 0)));
        // Clipped, not SKIPPED: an output too short for the band still gets
        // every row of it, or a small screen would show the desktop where the
        // bar's rows are while the tiling area is reserved for it anyway.
        // Read in the gap between the workspace cell and the status line,
        // which is the band's own colour whatever either of them draws.
        let gap = LAUNCHER_WIDTH + desk_width(1) + TEXT_LEFT / 2;
        for y in 0..height {
            assert_eq!(
                frame.get(y * stride + gap * 4..y * stride + gap * 4 + 4),
                Some(&BACKGROUND[..]),
                "row {y} is not the bar"
            );
        }
    }

    #[test]
    fn the_launcher_button_is_the_strips_first_square() {
        assert!(launcher_at(0, 0));
        assert!(launcher_at(LAUNCHER_WIDTH - 1, BAR_HEIGHT - 1));
        assert!(
            !launcher_at(LAUNCHER_WIDTH, 0),
            "the first cell is a workspace"
        );
        assert!(!launcher_at(0, BAR_HEIGHT), "below the bar is a window");
        // And a workspace's cell is never the button, whatever the strip holds.
        let desks = [1u8, 2, 3];
        for number in desks {
            let (left, width) = desk_cell(&desks, number).unwrap();
            assert!(left >= LAUNCHER_WIDTH && !launcher_at(left, 0));
            assert!(!launcher_at(left + width - 1, 0));
        }
    }

    #[test]
    fn the_launcher_mark_is_three_bars_inverted_while_the_launcher_is_up() {
        let (width, height) = (400usize, BAR_HEIGHT);
        let stride = width * 4;
        let button = |open: bool| {
            let mut frame = vec![0u8; stride * height];
            paint(
                &mut frame,
                width,
                height,
                stride,
                &Text::default(),
                &[1],
                0,
                open,
                None,
                "",
            );
            let mut pixels = Vec::new();
            for y in 0..BAR_HEIGHT {
                for x in 0..LAUNCHER_WIDTH {
                    let pixel = frame
                        .get(y * stride + x * 4..y * stride + x * 4 + 4)
                        .unwrap();
                    pixels.push(if pixel == INK {
                        1u8
                    } else {
                        assert_eq!(pixel, BACKGROUND, "({x}, {y}) is neither colour");
                        0
                    });
                }
            }
            pixels
        };
        let idle = button(false);
        // Exactly the three bars, and every one of them, in ink.
        let mut expected = vec![0u8; LAUNCHER_WIDTH * BAR_HEIGHT];
        for (left, top, w, h) in launcher_mark() {
            for y in top..top + h {
                for x in left..left + w {
                    expected[y * LAUNCHER_WIDTH + x] = 1;
                }
            }
        }
        assert_eq!(idle, expected, "the idle button is not the mark");
        let ink: usize = idle.iter().map(|p| usize::from(*p)).sum();
        assert_eq!(ink, 3 * MARK_WIDTH * MARK_THICK);
        // Centred in its square, so the air either side matches.
        let (left, top, w, _) = launcher_mark().next().unwrap();
        assert_eq!(left, LAUNCHER_WIDTH - left - w);
        let (_, last_top, _, last_h) = launcher_mark().last().unwrap();
        assert_eq!(top, BAR_HEIGHT - last_top - last_h);
        // Open, it is the same picture's inverse, as the active workspace is.
        let open: Vec<u8> = button(true);
        assert_eq!(open, idle.iter().map(|p| 1 - p).collect::<Vec<_>>());
    }
}
