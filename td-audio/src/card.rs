//! The card's mixer: the control node beside the active output's PCM
//! (applications/audio.md#reaching-the-hardware, "The card's mixer").
//!
//! Volume is multiplication in the daemon's mixer, so the card's own output
//! stage has one job: pass the mix at unity. A codec does not boot that way.
//! HD-audio brings its master switch up off and its master gain at the
//! bottom, and leaves turning them on to userspace; a laptop's mute LED then
//! shows that switch, lit. So the first time an output plays, each of its
//! card's output gains is set to 0 dB, and from then on the card's output
//! switches follow that output's mute, which is what the LED follows too.
//!
//! An output element is one named `<stage> Playback Switch` or `<stage>
//! Playback Volume` for a stage in `STAGES`, on the mixer interface. The
//! microphone mute (applications/audio.md#reaching-the-hardware, "The microphone mute") writes each
//! card's capture switches, `Capture Switch` and `<input> Capture Switch`, which is what a
//! ThinkPad's mic-mute LED shows. Nothing else is touched: in particular not the `Mic`, `Line` or
//! `Beep` playback elements, which route an input back into the output. A recording (audio.md, "Which
//! microphone") reads its card's microphone jacks and sets its capture gains to 0 dB.
//!
//! The node is the root-owned `/dev/snd/controlC<card>` td-seatd hands to the
//! audio account beside its playback nodes. Its buffers are fixed: no element
//! list is kept beyond `MAX_ELEMENTS`, and a card listing more than
//! `MAX_LISTED` elements is read no further.

use crate::sink::Ports;
use crate::sys::{self, ElemIds, ElemInfo, ElemValue, Tlv};
use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::fd::{AsRawFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

/// `O_NONBLOCK`: a control node read never parks the daemon's one thread.
const O_NONBLOCK: i32 = 0o4000;

/// What precedes the card number in the node's path.
const NODE_PREFIX: &[u8] = b"/dev/snd/controlC";

/// The output stages, by the name before ` Playback Switch` or ` Playback
/// Volume`: HD-audio's master and pins, the surround channels, and the
/// names USB audio gives its playback feature units.
const STAGES: &[&str] = &[
    "Master",
    "PCM",
    "Speaker",
    "Bass Speaker",
    "Headphone",
    "Headphone+LO",
    "Front",
    "Surround",
    "Center",
    "LFE",
    "Side",
    "Line Out",
];

const SWITCH_SUFFIX: &[u8] = b" Playback Switch";
const VOLUME_SUFFIX: &[u8] = b" Playback Volume";
/// HD-audio's ADC switch, which a ThinkPad's mic-mute LED shows, and any
/// named input's capture switch.
const CAPTURE_SWITCH: &[u8] = b"Capture Switch";
const CAPTURE_SUFFIX: &[u8] = b" Capture Switch";
/// The gains beside them. Boosts before the converter are left alone.
const CAPTURE_VOLUME: &[u8] = b"Capture Volume";
const CAPTURE_VOLUME_SUFFIX: &[u8] = b" Capture Volume";

/// Elements kept per card, for one purpose. An HD-audio laptop has five or
/// six output elements, one or two capture switches and a headphone jack.
const MAX_ELEMENTS: usize = 32;
/// Elements a card's list is read through. A card lists a few dozen.
const MAX_LISTED: u32 = 4096;

/// `SNDRV_CTL_ELEM_IFACE_MIXER`.
const IFACE_MIXER: i32 = 2;
/// `SNDRV_CTL_ELEM_IFACE_CARD`, where HD-audio puts its jacks.
const IFACE_CARD: i32 = 0;
/// The jack HD-audio names for a headphone (or headset) socket.
const HEADPHONE_JACK: &[u8] = b"Headphone Jack";
/// How HD-audio's names for a microphone socket end: `Mic Jack`, `Headset Mic
/// Jack`, `Front Mic Jack`. A pin with no detection is a `Phantom Jack`.
const MICROPHONE_JACK: &[u8] = b"Mic Jack";
/// How its name for a built-in microphone starts.
const INTERNAL: &[u8] = b"Internal";
/// The switch whose presence says the card has internal speakers.
const SPEAKER_SWITCH: &[u8] = b"Speaker Playback Switch";
/// `SNDRV_CTL_ELEM_TYPE_BOOLEAN` and `SNDRV_CTL_ELEM_TYPE_INTEGER`.
const TYPE_BOOLEAN: i32 = 1;
const TYPE_INTEGER: i32 = 2;
/// `SNDRV_CTL_ELEM_ACCESS_READ | SNDRV_CTL_ELEM_ACCESS_WRITE`.
const ACCESS_READWRITE: u32 = 0b11;
/// `SNDRV_CTL_ELEM_ACCESS_READ`, all a jack offers.
const ACCESS_READ: u32 = 0b1;
/// `SNDRV_CTL_ELEM_ACCESS_TLV_READ`.
const ACCESS_TLV_READ: u32 = 1 << 4;
/// The values `struct snd_ctl_elem_value` holds.
const MAX_VALUES: usize = 128;

/// `SNDRV_CTL_TLVT_*`.
const TLV_DB_SCALE: u32 = 1;
const TLV_DB_RANGE: u32 = 3;
const TLV_DB_MINMAX: u32 = 4;
const TLV_DB_MINMAX_MUTE: u32 = 5;
/// `SNDRV_CTL_TLVD_DB_SCALE_MASK`: the step's bits of the second word.
const DB_SCALE_STEP: u32 = 0xffff;

/// Offsets in `struct snd_ctl_elem_id`, pinned by `sys`'s layout test.
const ID_IFACE: usize = 4;
const ID_NAME: usize = 16;
const ID_NAME_LEN: usize = 44;
/// Offsets in `struct snd_ctl_elem_info`.
const INFO_TYPE: usize = 64;
const INFO_ACCESS: usize = 68;
const INFO_COUNT: usize = 72;
const INFO_MIN: usize = 80;
const INFO_MAX: usize = 88;
/// Where `struct snd_ctl_elem_value`'s values begin.
const VALUE_AT: usize = 72;

/// What an element does: an output stage's switch or gain, or a capture
/// switch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Role {
    Switch,
    Volume,
    /// A capture switch, which the microphone mute writes.
    Capture,
    /// A capture gain, set to 0 dB for a recording.
    CaptureVolume,
    /// A microphone jack: read-only, whether something is plugged in.
    MicrophoneJack,
    /// A headphone jack: read-only, whether something is plugged in.
    HeadphoneJack,
}

/// One element kept, as found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Element {
    numid: u32,
    /// Channels, each written alike.
    count: usize,
    role: Role,
    /// For a gain, the value that is 0 dB, or the nearest below it; `None`
    /// when its scale is unknown, and it is then left as it is.
    unity: Option<i64>,
}

/// What a card's mixer is opened for, and so which elements it keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    /// The playing output's stage: its switches and gains.
    Output,
    /// A recording: its capture gains and microphone jacks.
    Record,
    /// The microphone mute: its capture switches, with no gain described.
    Input,
}

impl Purpose {
    fn keeps(self, role: Role) -> bool {
        match self {
            Self::Output => matches!(role, Role::Switch | Role::Volume | Role::HeadphoneJack),
            Self::Record => matches!(role, Role::CaptureVolume | Role::MicrophoneJack),
            Self::Input => role == Role::Capture,
        }
    }
}

/// A card's mixer, open for one purpose.
pub struct Card {
    file: File,
    elements: [Option<Element>; MAX_ELEMENTS],
    /// Whether the card has internal speakers: a `Speaker Playback Switch`.
    speakers: bool,
}

impl Card {
    /// Open card `card`'s control node and find its output elements and its headphone jack.
    pub fn open(card: u32) -> io::Result<Self> {
        Self::open_for(card, Purpose::Output)
    }

    fn open_for(card: u32, purpose: Purpose) -> io::Result<Self> {
        let mut path = [0u8; NODE_PREFIX.len() + 10];
        let length = node_path(card, &mut path)?;
        let node = path.get(..length).ok_or_else(|| invalid("card path"))?;
        Self::open_path(Path::new(OsStr::from_bytes(node)), purpose)
    }

    fn open_path(path: &Path, purpose: Purpose) -> io::Result<Self> {
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NONBLOCK)
            .open(path)?;
        let mut card = Self {
            file,
            elements: [None; MAX_ELEMENTS],
            speakers: false,
        };
        card.discover(purpose)?;
        Ok(card)
    }

    fn fd(&self) -> RawFd {
        self.file.as_raw_fd()
    }

    /// Read the card's element list a page at a time and keep the elements
    /// `purpose` keeps, each described.
    fn discover(&mut self, purpose: Purpose) -> io::Result<()> {
        let mut ids = ElemIds::zeroed();
        let mut offset = 0u32;
        let mut kept = 0usize;
        let mut failure = None;
        loop {
            let page = sys::elem_list(self.fd(), offset, &mut ids)?;
            let limit = page.count.min(MAX_LISTED);
            for at in 0..page.used {
                let start = at.saturating_mul(sys::ELEM_ID_LEN);
                let Some(id) = ids.0.get(start..start.saturating_add(sys::ELEM_ID_LEN)) else {
                    break;
                };
                let Some(role) = element_role(id).filter(|role| purpose.keeps(*role)) else {
                    continue;
                };
                // An element that will not describe, removed since the
                // list was read, say, is passed over; only a card none of
                // whose kept elements describe is refused.
                if role == Role::Switch && id_name(id) == Some(SPEAKER_SWITCH) {
                    self.speakers = true;
                }
                let element = match self.describe(id, role) {
                    Ok(Some(element)) => element,
                    Ok(None) => continue,
                    Err(error) => {
                        failure = Some(error);
                        continue;
                    }
                };
                if let Some(slot) = self.elements.get_mut(kept) {
                    *slot = Some(element);
                    kept += 1;
                }
            }
            let read = u32::try_from(page.used).unwrap_or(u32::MAX);
            offset = offset.saturating_add(read);
            if page.used == 0 || offset >= limit {
                return match failure {
                    Some(error) if kept == 0 => Err(error),
                    _ => Ok(()),
                };
            }
        }
    }

    /// An output element's type, channels and range, and for a gain its
    /// unity; `None` for one that is not a read-write boolean or integer, or
    /// for a jack a readable boolean.
    fn describe(&self, id: &[u8], role: Role) -> io::Result<Option<Element>> {
        let mut info = ElemInfo::zeroed();
        let Some(head) = info.0.get_mut(..sys::ELEM_ID_LEN) else {
            return Err(invalid("element info"));
        };
        head.copy_from_slice(id);
        sys::elem_info(self.fd(), &mut info)?;
        let numid = read_u32(id, 0)?;
        let kind = read_i32(&info.0, INFO_TYPE)?;
        let access = read_u32(&info.0, INFO_ACCESS)?;
        let count = usize::try_from(read_u32(&info.0, INFO_COUNT)?).unwrap_or(0);
        let wanted = match role {
            Role::Switch | Role::Capture | Role::HeadphoneJack | Role::MicrophoneJack => {
                TYPE_BOOLEAN
            }
            Role::Volume | Role::CaptureVolume => TYPE_INTEGER,
        };
        let needed = match role {
            Role::HeadphoneJack | Role::MicrophoneJack => ACCESS_READ,
            _ => ACCESS_READWRITE,
        };
        if kind != wanted || access & needed != needed || count == 0 || count > MAX_VALUES {
            return Ok(None);
        }
        let unity = if wanted == TYPE_INTEGER && access & ACCESS_TLV_READ != 0 {
            let min = read_i64(&info.0, INFO_MIN)?;
            let max = read_i64(&info.0, INFO_MAX)?;
            let mut tlv = Tlv::zeroed();
            match sys::tlv_read(self.fd(), numid, &mut tlv) {
                Ok(()) => unity_value(tlv.data(), min, max),
                Err(_) => None,
            }
        } else {
            None
        };
        Ok(Some(Element {
            numid,
            count,
            role,
            unity,
        }))
    }

    /// Set each output gain whose scale is known to 0 dB. Every element is
    /// tried; the first failure is the answer.
    pub fn unity(&mut self) -> io::Result<()> {
        self.set_unity(Role::Volume)
    }

    fn set_unity(&mut self, role: Role) -> io::Result<()> {
        let mut outcome = Ok(());
        for element in self.elements.into_iter().flatten() {
            let Some(unity) = element.unity.filter(|_| element.role == role) else {
                continue;
            };
            let written = self.write(element, unity);
            outcome = outcome.and(written);
        }
        outcome
    }

    /// Turn every output switch off for a mute, on otherwise. Every element
    /// is tried; the first failure is the answer.
    pub fn set_muted(&mut self, muted: bool) -> io::Result<()> {
        self.set_switches(Role::Switch, muted)
    }

    /// Where the card plays, as its headphone jack says
    /// (applications/audio.md#reaching-the-hardware, "Ports"): `None` for a card with no headphone
    /// jack, which has nothing to say. A jack that will not read is the error.
    pub fn ports(&self) -> io::Result<Option<Ports>> {
        let plugged = self.plugged(Role::HeadphoneJack)?;
        Ok(plugged.map(|headphones| Ports {
            speakers: self.speakers,
            headphones,
        }))
    }

    /// Whether anything is in a jack of `role`: `None` for a card with none.
    fn plugged(&self, role: Role) -> io::Result<Option<bool>> {
        let mut plugged = None;
        for element in self.elements.into_iter().flatten() {
            if element.role != role {
                continue;
            }
            let mut buffer = ElemValue::zeroed();
            fill(&mut buffer, element.numid, 0, 0)?;
            sys::elem_read(self.fd(), &mut buffer)?;
            let value = read_i64(&buffer.0, VALUE_AT)?;
            plugged = Some(plugged.unwrap_or(false) || value != 0);
        }
        Ok(plugged)
    }

    /// Turn every capture switch off for the microphone mute, on otherwise.
    pub fn set_input_muted(&mut self, muted: bool) -> io::Result<()> {
        self.set_switches(Role::Capture, muted)
    }

    /// Every switch in `role`, off for a mute; the first failure is the
    /// answer, every element tried.
    fn set_switches(&mut self, role: Role, muted: bool) -> io::Result<()> {
        let mut outcome = Ok(());
        for element in self.elements.into_iter().flatten() {
            if element.role != role {
                continue;
            }
            let written = self.write(element, i64::from(!muted));
            outcome = outcome.and(written);
        }
        outcome
    }

    /// Write `value` to every channel of `element`.
    fn write(&self, element: Element, value: i64) -> io::Result<()> {
        let mut buffer = ElemValue::zeroed();
        fill(&mut buffer, element.numid, element.count, value)?;
        sys::elem_write(self.fd(), &mut buffer)
    }
}

/// Open card `card`'s mixer and set its capture switches to the microphone
/// mute (applications/audio.md#reaching-the-hardware, "The microphone mute"): the server's input
/// follower.
pub fn set_input_muted(card: u32, muted: bool) -> io::Result<()> {
    Card::open_for(card, Purpose::Input)?.set_input_muted(muted)
}

/// Whether a microphone is plugged into one of card `card`'s jacks.
pub fn microphone_plugged(card: u32) -> io::Result<bool> {
    let card = Card::open_for(card, Purpose::Record)?;
    Ok(card.plugged(Role::MicrophoneJack)?.unwrap_or(false))
}

/// Set card `card`'s capture gains to 0 dB (applications/audio.md#reaching-the-hardware, "Which
/// microphone").
pub fn set_capture_unity(card: u32) -> io::Result<()> {
    Card::open_for(card, Purpose::Record)?.set_unity(Role::CaptureVolume)
}

/// `/dev/snd/controlC<card>` into `out`; its length.
fn node_path(card: u32, out: &mut [u8]) -> io::Result<usize> {
    let head = out
        .get_mut(..NODE_PREFIX.len())
        .ok_or_else(|| invalid("card path"))?;
    head.copy_from_slice(NODE_PREFIX);
    let mut digits = [0u8; 10];
    let mut left = card;
    let mut count = 0usize;
    loop {
        let digit = u8::try_from(left % 10).unwrap_or(0);
        if let Some(slot) = digits.get_mut(count) {
            *slot = b'0' + digit;
        }
        count += 1;
        left /= 10;
        if left == 0 || count >= digits.len() {
            break;
        }
    }
    let mut length = NODE_PREFIX.len();
    for at in (0..count).rev() {
        let digit = digits
            .get(at)
            .copied()
            .ok_or_else(|| invalid("card path"))?;
        let slot = out.get_mut(length).ok_or_else(|| invalid("card path"))?;
        *slot = digit;
        length += 1;
    }
    Ok(length)
}

/// An element id's name, up to its terminator.
fn id_name(id: &[u8]) -> Option<&[u8]> {
    id.get(ID_NAME..ID_NAME + ID_NAME_LEN)?
        .split(|byte| *byte == 0)
        .next()
}

/// What an element id names, if it is an output stage's switch or gain or a
/// capture switch on the mixer interface, or the card's headphone jack.
fn element_role(id: &[u8]) -> Option<Role> {
    let iface = read_i32(id, ID_IFACE).ok()?;
    let name = id_name(id)?;
    if iface == IFACE_CARD {
        return if name == HEADPHONE_JACK {
            Some(Role::HeadphoneJack)
        } else {
            (name.ends_with(MICROPHONE_JACK) && !name.starts_with(INTERNAL))
                .then_some(Role::MicrophoneJack)
        };
    }
    if iface != IFACE_MIXER {
        return None;
    }
    if name == CAPTURE_SWITCH || name.ends_with(CAPTURE_SUFFIX) {
        return Some(Role::Capture);
    }
    if name == CAPTURE_VOLUME || name.ends_with(CAPTURE_VOLUME_SUFFIX) {
        return Some(Role::CaptureVolume);
    }
    let (stage, role) = if let Some(stage) = name.strip_suffix(SWITCH_SUFFIX) {
        (stage, Role::Switch)
    } else {
        (name.strip_suffix(VOLUME_SUFFIX)?, Role::Volume)
    };
    STAGES
        .iter()
        .any(|known| known.as_bytes() == stage)
        .then_some(role)
}

/// The highest value of a gain in `min..=max` that is at most 0 dB, from its
/// TLV dB description; `None` for a scale this does not read.
fn unity_value(tlv: &[u8], min: i64, max: i64) -> Option<i64> {
    if max < min {
        return None;
    }
    let kind = word(tlv, 0)?;
    let length = usize::try_from(word(tlv, 1)?).ok()?;
    let payload = tlv.get(8..8usize.checked_add(length)?)?;
    match kind {
        TLV_DB_RANGE => range_unity(payload, min, max),
        _ => scale(kind, payload).and_then(|scale| scale.unity(min, max)),
    }
}

/// A dB scale over one run of values.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scale {
    /// `dB = floor + (value - first) * step`, in hundredths.
    Steps { floor: i64, step: i64 },
    /// dB runs linearly from `floor` at the first value to `ceiling` at the
    /// last, in hundredths.
    Span { floor: i64, ceiling: i64 },
}

impl Scale {
    /// The dB at the run's first value.
    fn floor(self) -> i64 {
        match self {
            Self::Steps { floor, .. } | Self::Span { floor, .. } => floor,
        }
    }

    fn unity(self, first: i64, last: i64) -> Option<i64> {
        let below = match self {
            Self::Steps { floor, step } => {
                if step <= 0 {
                    // One value at one level, as a range table writes a
                    // fixed step; any other stepless scale says nothing.
                    return (first == last && floor <= 0).then_some(first);
                }
                if floor >= 0 {
                    0
                } else {
                    floor.checked_neg()? / step
                }
            }
            Self::Span { floor, ceiling } => {
                if ceiling <= floor {
                    return None;
                }
                if floor >= 0 {
                    0
                } else {
                    let span = last.checked_sub(first)?;
                    floor.checked_neg()?.checked_mul(span)? / ceiling.checked_sub(floor)?
                }
            }
        };
        Some(first.checked_add(below)?.min(last))
    }
}

/// A `DB_SCALE` or `DB_MINMAX[_MUTE]` payload.
fn scale(kind: u32, payload: &[u8]) -> Option<Scale> {
    let low = i64::from(word(payload, 0)? as i32);
    let high = word(payload, 1)?;
    match kind {
        TLV_DB_SCALE => Some(Scale::Steps {
            floor: low,
            step: i64::from(high & DB_SCALE_STEP),
        }),
        TLV_DB_MINMAX | TLV_DB_MINMAX_MUTE => Some(Scale::Span {
            floor: low,
            ceiling: i64::from(high as i32),
        }),
        _ => None,
    }
}

/// A `DB_RANGE` container: runs of `(first, last, item)`, ordered by value
/// and dB. The answer is the unity of the last run that starts at or below
/// 0 dB.
fn range_unity(mut payload: &[u8], min: i64, max: i64) -> Option<i64> {
    let mut best = None;
    while !payload.is_empty() {
        let first = i64::from(word(payload, 0)? as i32);
        let last = i64::from(word(payload, 1)? as i32);
        let kind = word(payload, 2)?;
        let length = usize::try_from(word(payload, 3)?).ok()?;
        let end = 16usize.checked_add(length)?;
        let body = payload.get(16..end)?;
        payload = payload.get(end..)?;
        let run = scale(kind, body)?;
        if first > max || last < min || last < first {
            break;
        }
        if run.floor() > 0 {
            // Every value from here is above 0 dB: a range that starts
            // there is set to its bottom, as a single scale would be.
            return best.or(Some(first.clamp(min, max)));
        }
        best = run
            .unity(first, last)
            .map(|value| value.clamp(min, max))
            .or(best);
    }
    best
}

/// Native-endian 32-bit word `n` of `bytes`.
fn word(bytes: &[u8], n: usize) -> Option<u32> {
    let at = n.checked_mul(4)?;
    let slice: [u8; 4] = bytes.get(at..at.checked_add(4)?)?.try_into().ok()?;
    Some(u32::from_ne_bytes(slice))
}

/// An element value naming `numid`, with `count` channels set to `value`.
fn fill(buffer: &mut ElemValue, numid: u32, count: usize, value: i64) -> io::Result<()> {
    buffer
        .0
        .get_mut(..4)
        .ok_or_else(|| invalid("element value"))?
        .copy_from_slice(&numid.to_ne_bytes());
    for channel in 0..count.min(MAX_VALUES) {
        let at = VALUE_AT.saturating_add(channel.saturating_mul(8));
        buffer
            .0
            .get_mut(at..at.saturating_add(8))
            .ok_or_else(|| invalid("element value"))?
            .copy_from_slice(&value.to_ne_bytes());
    }
    Ok(())
}

fn invalid(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn read_u32(bytes: &[u8], at: usize) -> io::Result<u32> {
    let slice: [u8; 4] = bytes
        .get(at..at.saturating_add(4))
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| invalid("short control structure"))?;
    Ok(u32::from_ne_bytes(slice))
}

fn read_i32(bytes: &[u8], at: usize) -> io::Result<i32> {
    read_u32(bytes, at).map(|value| value as i32)
}

fn read_i64(bytes: &[u8], at: usize) -> io::Result<i64> {
    let slice: [u8; 8] = bytes
        .get(at..at.saturating_add(8))
        .and_then(|slice| slice.try_into().ok())
        .ok_or_else(|| invalid("short control structure"))?;
    Ok(i64::from_ne_bytes(slice))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;

    fn id(iface: i32, name: &str) -> [u8; sys::ELEM_ID_LEN] {
        let mut id = [0u8; sys::ELEM_ID_LEN];
        id[0..4].copy_from_slice(&7u32.to_ne_bytes());
        id[ID_IFACE..ID_IFACE + 4].copy_from_slice(&iface.to_ne_bytes());
        id[ID_NAME..ID_NAME + name.len()].copy_from_slice(name.as_bytes());
        id
    }

    fn words(values: &[i64]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| (*value as u32).to_ne_bytes())
            .collect()
    }

    #[test]
    fn the_node_is_the_cards_control_device() {
        let mut out = [0u8; 32];
        for (card, expected) in [
            (0, "/dev/snd/controlC0"),
            (2, "/dev/snd/controlC2"),
            (31, "/dev/snd/controlC31"),
            (u32::MAX, "/dev/snd/controlC4294967295"),
        ] {
            let length = node_path(card, &mut out).unwrap();
            assert_eq!(&out[..length], expected.as_bytes());
        }
        assert!(node_path(1, &mut [0u8; 8]).is_err());
    }

    /// The T14s Gen 4's ALC257 and the HD-audio master, kept; the
    /// input-to-output loopbacks, the capture side, the beep and a jack,
    /// left alone.
    #[test]
    fn only_output_stages_are_output_elements() {
        for (name, role) in [
            ("Master Playback Switch", Role::Switch),
            ("Master Playback Volume", Role::Volume),
            ("Speaker Playback Switch", Role::Switch),
            ("Speaker Playback Volume", Role::Volume),
            ("Headphone Playback Switch", Role::Switch),
            ("Headphone Playback Volume", Role::Volume),
            ("PCM Playback Volume", Role::Volume),
            ("Bass Speaker Playback Switch", Role::Switch),
            ("Capture Switch", Role::Capture),
            ("Internal Mic Capture Switch", Role::Capture),
            ("Capture Volume", Role::CaptureVolume),
            ("Mic Capture Volume", Role::CaptureVolume),
        ] {
            assert_eq!(element_role(&id(IFACE_MIXER, name)), Some(role), "{name}");
        }
        for name in [
            "Mic Playback Switch",
            "Mic Playback Volume",
            "Line Playback Switch",
            "Beep Playback Switch",
            "Mic Boost Volume",
            "Auto-Mute Mode",
            "Headphone Jack",
            "Master Playback Switc",
            "Speaker Playback Switch Extra",
        ] {
            assert_eq!(element_role(&id(IFACE_MIXER, name)), None, "{name}");
        }
        // Off the mixer interface, only the card's headphone jack is read.
        assert_eq!(element_role(&id(0, "Master Playback Switch")), None);
        assert_eq!(
            element_role(&id(IFACE_CARD, "Headphone Jack")),
            Some(Role::HeadphoneJack)
        );
        for jack in ["Mic Jack", "Headset Mic Jack", "Front Mic Jack"] {
            let role = element_role(&id(IFACE_CARD, jack));
            assert_eq!(role, Some(Role::MicrophoneJack), "{jack}");
        }
        for jack in [
            "Internal Mic Jack",
            "Mic Phantom Jack",
            "Line Jack",
            "Speaker Phantom Jack",
            "HDMI/DP,pcm=3 Jack",
        ] {
            assert_eq!(element_role(&id(IFACE_CARD, jack)), None, "{jack}");
        }
        assert_eq!(element_role(&id(IFACE_MIXER, "Headphone Jack")), None);
        // A name filling the whole field, with no terminator, still reads.
        let full = "Headphone+LO Playback Switch".to_string() + &"x".repeat(16);
        assert_eq!(full.len(), ID_NAME_LEN);
        assert_eq!(element_role(&id(IFACE_MIXER, &full)), None);
    }

    /// HD-audio's amp: 87 steps of 0.75 dB from -64.5 dB, 0 dB at the top.
    #[test]
    fn a_db_scale_is_set_to_its_zero_db_step() {
        let tlv = words(&[1, 8, -6450, 75]);
        assert_eq!(unity_value(&tlv, 0, 87), Some(86));
        // The mute flag sits above the step's bits and does not change it.
        let muting = words(&[1, 8, -6450, 75 | 0x10000]);
        assert_eq!(unity_value(&muting, 0, 87), Some(86));
        // A scale with gain above 0 dB stops at the step at or below 0 dB.
        let boost = words(&[1, 8, -4650, 150]);
        assert_eq!(unity_value(&boost, 0, 63), Some(31));
        // A scale that never reaches 0 dB is set to its top.
        assert_eq!(unity_value(&words(&[1, 8, -6000, 100]), 0, 31), Some(31));
        // One that starts above 0 dB is set to its bottom.
        assert_eq!(unity_value(&words(&[1, 8, 600, 100]), 0, 31), Some(0));
        // A zero step says nothing.
        assert_eq!(unity_value(&words(&[1, 8, -6000, 0]), 0, 31), None);
    }

    /// USB audio's feature units describe a span: the value proportional
    /// to where 0 dB falls in it.
    #[test]
    fn a_db_span_is_set_where_zero_db_falls() {
        let tlv = words(&[4, 8, -12800, 0]);
        assert_eq!(unity_value(&tlv, 0, 255), Some(255));
        let boost = words(&[5, 8, -3000, 1000]);
        assert_eq!(unity_value(&boost, 0, 40), Some(30));
        assert_eq!(unity_value(&words(&[4, 8, 0, 0]), 0, 40), None);
    }

    /// A range container of two runs: the second starts below 0 dB and holds
    /// it; a third above 0 dB is not reached.
    #[test]
    fn a_db_range_is_set_in_the_run_that_holds_zero_db() {
        let tlv = words(&[
            3, 72, //
            0, 9, 1, 8, -9900, 500, //
            10, 39, 1, 8, -4900, 175, //
            40, 63, 1, 8, 100, 100,
        ]);
        assert_eq!(unity_value(&tlv, 0, 63), Some(38));
        // A container whose length overruns the buffer says nothing.
        let short = words(&[3, 200, 0, 9, 1, 8, -9900, 500]);
        assert_eq!(unity_value(&short, 0, 63), None);
        // A stepless one-value run, as range tables write a fixed level,
        // is that value; one after it that says nothing keeps the answer.
        let fixed = words(&[
            3, 48, //
            0, 0, 1, 8, -9999, 0, //
            1, 5, 1, 8, -600, 0,
        ]);
        assert_eq!(unity_value(&fixed, 0, 5), Some(0));
        // A range whose first run starts above 0 dB is set to its bottom,
        // as a single such scale is.
        let loud = words(&[3, 24, 0, 9, 1, 8, 100, 50]);
        assert_eq!(unity_value(&loud, 0, 9), Some(0));
        // Bounds are signed: a run starting below zero reads as such.
        let signed = words(&[3, 24, -4, 4, 1, 8, -400, 100]);
        assert_eq!(unity_value(&signed, -4, 4), Some(0));
    }

    /// Linear volume, channel maps and nonsense are not read.
    #[test]
    fn an_unknown_scale_leaves_the_gain_alone() {
        assert_eq!(unity_value(&words(&[2, 8, -6000, 0]), 0, 100), None);
        assert_eq!(unity_value(&words(&[0x101, 8, 3, 4]), 0, 100), None);
        assert_eq!(unity_value(&[], 0, 100), None);
        assert_eq!(unity_value(&words(&[1, 8, -6000, 100]), 10, 0), None);
    }

    #[test]
    fn a_value_names_its_element_and_sets_every_channel() {
        let mut value = ElemValue::zeroed();
        fill(&mut value, 12, 2, 86).unwrap();
        assert_eq!(read_u32(&value.0, 0).unwrap(), 12);
        assert_eq!(read_i64(&value.0, VALUE_AT).unwrap(), 86);
        assert_eq!(read_i64(&value.0, VALUE_AT + 8).unwrap(), 86);
        assert_eq!(read_i64(&value.0, VALUE_AT + 16).unwrap(), 0);
        // More channels than the structure holds fill what it holds.
        fill(&mut value, 12, 1000, 1).unwrap();
        assert_eq!(read_i64(&value.0, VALUE_AT + 127 * 8).unwrap(), 1);
    }

    /// A node that is not a control device is refused at the first request,
    /// not taken for a card with no outputs.
    #[test]
    fn a_file_that_is_no_control_node_is_refused() {
        let dir = td_fs::TempDir::new("td-audio-card").unwrap();
        let path = dir.path().join("controlC0");
        std::fs::write(&path, b"").unwrap();
        let error = Card::open_path(&path, Purpose::Output).err().unwrap();
        assert_eq!(error.raw_os_error(), Some(25));
        assert!(Card::open_path(&dir.path().join("absent"), Purpose::Input).is_err());
    }
}
