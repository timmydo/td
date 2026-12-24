//! Print's screenshot (DESIGN.md, "Screenshots"). The press captures the
//! public scene without the cursor, and the chooser card keeps it until a
//! key copies it to the clipboard as `image/png`, saves it in the home
//! folder, or drops it. Encoding and the file write run on a worker of
//! their own, so neither holds the runtime lock nor the input reader.

mod link {
    //! Nonblocking requests to the seat's td-agent. A reply is valid only
    //! on the socket owned by the current step or hands-free prompt.

    use std::io::{ErrorKind, Read, Write};
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    pub(crate) struct Link {
        stream: UnixStream,
        pending: Option<(u8, [u8; 32], Instant)>,
    }

    impl Link {
        pub fn new(stream: UnixStream) -> Result<Self, ()> {
            stream.set_nonblocking(true).map_err(|_| ())?;
            Ok(Self {
                stream,
                pending: None,
            })
        }

        pub fn sample(&mut self, now: Instant, kind: u8, data: &[u8]) -> Result<Option<u8>, ()> {
            let mut hash = crate::sha256::Sha256::new();
            if kind == b'T' {
                hash.update(data);
            }
            let digest = hash.finalize();
            let mut interrupt = false;
            if let Some((sent, previous, until)) = self.pending {
                let mut answer = [0];
                match self.stream.read(&mut answer) {
                    Ok(1) => {
                        self.pending = None;
                        let [decision] = answer;
                        if sent == kind && previous == digest && decision != b'W' {
                            if kind == b'V' && decision == b'I' {
                                interrupt = true;
                            } else {
                                return Ok(Some(decision));
                            }
                        }
                    }
                    Err(e)
                        if now < until
                            && matches!(
                                e.kind(),
                                ErrorKind::WouldBlock | ErrorKind::Interrupted
                            ) =>
                    {
                        return Ok(None)
                    }
                    _ => return Err(()),
                }
            }
            if data.len() > 4096 {
                return Err(());
            }
            let [hi, lo] = (data.len() as u16).to_be_bytes();
            self.stream
                .write_all(&[kind, hi, lo])
                .and_then(|()| self.stream.write_all(data))
                .map_err(|_| ())?;
            self.pending = Some((kind, digest, now + Duration::from_secs(5)));
            Ok(interrupt.then_some(b'I'))
        }
    }

    pub(crate) struct HandsFree {
        until: Instant,
        link: Option<Link>,
    }

    impl HandsFree {
        pub fn start() -> Self {
            Self {
                until: Instant::now() + Duration::from_secs(10),
                link: None,
            }
        }

        pub fn waiting(&self) -> bool {
            self.link.is_none() && Instant::now() < self.until
        }

        pub fn end_turn(&mut self) {
            // Drain the old reply even if the next recording also sends V.
            if let Some((tag, _, _)) = self.link.as_mut().and_then(|l| l.pending.as_mut()) {
                *tag = 0;
            }
        }

        pub fn attach(&mut self, socket: UnixStream, queued: bool) -> Result<(), ()> {
            if !self.waiting() {
                return Err(());
            }
            let mut link = Link::new(socket)?;
            link.stream
                .write_all(&[if queued { 2 } else { 1 }])
                .map_err(|_| ())?;
            self.link = Some(link);
            Ok(())
        }

        pub fn sample(&mut self, recording: Option<&super::Recording>) -> Result<Option<u8>, ()> {
            if self.waiting() {
                return Ok(None);
            }
            let link = self.link.as_mut().ok_or(())?;
            let (kind, data) = match recording {
                Some(r) if r.submitting => return Ok(None),
                Some(r) => (
                    if r.held.is_some() { b'H' } else { b'V' },
                    r.peaks.get(..r.used).ok_or(())?,
                ),
                None => (b'A', &[][..]),
            };
            link.sample(Instant::now(), kind, data)
        }
    }
}
pub(crate) use link::{HandsFree, Link};

use td_agent_prompt::{Card, Draw, Key, Microphone, Progress, View, WAVE_LENGTH};
const _: () = assert!(crate::text::CELL_WIDTH == td_agent_prompt::CELL_WIDTH);
use crate::clock::Clock;
use crate::help::Row;
use crate::runtime::Runtime;
use crate::text::Text;
use crate::ui;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const CARD_WIDTH: usize = 460;
const CARD_PADDING: usize = 24;
const TITLE_TOP: usize = 18;
const FIRST_ROW_TOP: usize = 48;
const ROW_STEP: usize = 24;
const BOTTOM_PADDING: usize = 10;
const KEYS_LEFT: usize = 20;
const ACTION_LEFT: usize = 180;
const CARD: [u8; 4] = [0x18, 0x20, 0x28, 0];
/// Saves name a second; a second save within it takes the next suffix.
const MAX_SUFFIX: u32 = 9;

/// What the input layer asks of the chooser: `Take` is Print, the rest are
/// the card's keys.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ScreenshotAction {
    Take,
    Ask,
    Pause,
    Tab,
    Review,
    Left,
    Right,
    Delete,
    CopyAnswer,
    VoiceMode,
    RecordMemo,
    HandsFree,
    Type(u8),
    Backspace,
    Submit,
    PointerPress,
    Copy,
    Save,
    Cancel,
}

const COPY: Row = Row {
    keys: "C / ENTER",
    action: "COPY TO CLIPBOARD",
};
const SAVE: Row = Row {
    keys: "S",
    action: "SAVE IN HOME FOLDER",
};
const CANCEL: Row = Row {
    keys: "ESCAPE",
    action: "CANCEL",
};

/// The card's rows: saving only where this compositor can write the home
/// folder.
pub fn rows(saves: bool) -> impl Iterator<Item = &'static Row> {
    std::iter::once(&COPY)
        .chain(saves.then_some(&SAVE))
        .chain(std::iter::once(&CANCEL))
}

/// The output's public pixels at the press: BGRX rows of `width * 4`
/// bytes, the frame layout the scene renders.
pub(crate) struct Capture {
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<u8>,
}

impl Capture {
    /// Packed RGB, dropping each pixel's unused byte.
    fn into_rgb(mut self) -> Result<Vec<u8>, String> {
        let count = self.pixels.len() / 4;
        if self.width.checked_mul(self.height) != Some(count) {
            return Err(String::new());
        }
        // Each packed triple ends before the next source pixel.
        for index in 0..count {
            let &[b, g, r, _] = self
                .pixels
                .as_chunks::<4>()
                .0
                .get(index)
                .ok_or_else(String::new)?;
            *self
                .pixels
                .as_chunks_mut::<3>()
                .0
                .get_mut(index)
                .ok_or_else(String::new)? = [r, g, b];
        }
        self.pixels.truncate(count * 3);
        Ok(self.pixels)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Destination {
    Clipboard,
    Home,
}

pub(crate) struct Job {
    pub capture: Capture,
    pub destination: Destination,
    /// The selection when the key was pressed, which a copy replaces only
    /// if it is still the selection when the picture is ready.
    pub replaces: Option<crate::runtime::DataSourceIdentity>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct PromptTile {
    pub registry: Option<App>,
    pub surface: crate::commit::Target,
    pub rect: crate::layout::Rect,
    pub app: &'static str,
}

#[derive(Clone, Copy)]
pub(crate) struct Choices {
    pub tiles: [Option<PromptTile>; 8],
    pub layout_key: [u8; 32],
    pub terminals: usize,
    pub revisions: [u64; 8],
    pub digests: [Option<[u8; 32]>; 8],
    pub samples: [Option<u64>; 8],
    pub workspace: u8,
}

pub(crate) use td_agent_prompt::App;

pub(crate) struct AppPlan {
    pub layout: td_agent_prompt::AppLayout<PromptTile>,
    pub until: Instant,
}

impl AppPlan {
    fn parse(choices: Choices, answer: &[u8]) -> Option<Self> {
        let request = td_agent_prompt::AppRequest::parse(std::str::from_utf8(answer).ok()?)?;
        let layout = request.bind(choices.workspace, |app| {
            choices
                .tiles
                .iter()
                .flatten()
                .copied()
                .find(|t| app.matches(t.app) || t.registry == Some(app))
        });
        Some(Self {
            layout,
            until: Instant::now() + Duration::from_secs(90),
        })
    }
}

pub(crate) fn action_text(answer: &[u8]) -> Option<&[u8]> {
    let end = answer.iter().position(|b| *b == 0).unwrap_or(answer.len());
    if answer.get(end..)?.iter().any(|b| *b != 0) {
        return None;
    }
    Some(answer.get(..end)?.trim_ascii())
}

pub(crate) fn native_offer(text: &str) -> Option<(u64, &str)> {
    let header = text.lines().next()?.strip_prefix("Actions ")?;
    let (revision, names) = header.split_once(' ')?;
    let revision = revision.parse::<u64>().ok()?;
    (revision != 0
        && (1..=160).contains(&names.len())
        && names.split(' ').all(|name| {
            !name.is_empty() && name.bytes().all(|b| b.is_ascii_lowercase() || b == b'_')
        }))
    .then_some((revision, names))
}

pub(crate) fn native_request<'a>(
    op: &'a [u8],
    choices: &Choices,
    live: &str,
) -> Option<(u64, &'a str)> {
    let [digit @ b'1'..=b'8', b' ', arg @ ..] = op.strip_prefix(b"APP ")? else {
        return None;
    };
    let slot = usize::from(digit.checked_sub(b'1')?);
    let payload = std::str::from_utf8(arg).ok()?.strip_suffix('|')?;
    let (rev, rest) = payload.split_once(' ')?;
    let (name, value) = rest.split_once(' ')?;
    let (current, actions) = native_offer(live)?;
    (matches!(rev.as_bytes().first(), Some(b'1'..=b'9'))
        && rev.parse::<u64>().ok()? == current
        && *choices.revisions.get(slot)? == current
        && actions.split(' ').any(|a| a == name)
        && payload.len() <= 288
        && value.len() <= 240
        && value.bytes().all(|b| (32..=126).contains(&b)))
    .then_some((current, payload))
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct TerminalRead {
    tile: PromptTile,
    pub view: u64,
    digest: [u8; 32],
}

impl TerminalRead {
    pub fn new(tile: PromptTile, text: &str) -> Option<Self> {
        let (header, text) = text.split_once('\n')?;
        let view = header.strip_prefix("Terminal view ")?.parse().ok()?;
        // Snapshot::describe also emits a header and optional selection.
        if tile.app != "td-term"
            || !text.lines().any(|line| {
                line.split_once(' ').is_some_and(|(row, content)| {
                    row.parse::<u32>().is_ok_and(|n| n > 0) && !content.trim().is_empty()
                })
            })
        {
            return None;
        }
        let mut hash = crate::sha256::Sha256::new();
        hash.update(text.as_bytes());
        Some(Self {
            tile,
            view,
            digest: hash.finalize(),
        })
    }
}

// The suffix preserves trailing spaces through action_text's trimming.
pub(crate) fn terminal_keys(op: &[u8]) -> Option<(&str, &'static str)> {
    let [b'1'..=b'8', b' ', arg @ ..] = op.strip_prefix(b"KEYS ")? else {
        return None;
    };
    let (text, mode) = std::str::from_utf8(arg).ok()?.rsplit_once('|')?;
    let enter = match mode {
        "enter" => "\r",
        "type" if !text.is_empty() => "",
        _ => return None,
    };
    if text.len() > 240 || !text.bytes().all(|b| (32..=126).contains(&b)) {
        return None;
    }
    Some((text, enter))
}

/// Reserve the last round for a final answer or action.
/// A task retains no pictures between submissions.
pub(crate) struct Task {
    pub until: Instant,
    pub ready: Option<(Instant, u8)>,
    pub follow_up: Option<Link>,
    pub steps: usize,
    pub observed: bool,
    pub listed: bool,
    pub query: Option<(PromptTile, u64)>,
    pub native: Option<(PromptTile, u64)>,
    pub monitor: Option<PromptTile>,
    pub summarizing: bool,
    pub terminal_read: Option<TerminalRead>,
    pub terminal_count: Option<usize>,
    pub web_read: Option<(PromptTile, u64)>,
    pub evidence: String,
    seen: Vec<[u8; 32]>,
    pub started: Instant,
    pub limit: usize,
    pub watch: Option<(PromptTile, [u8; 32])>,
    pub redrawn: bool,
    pub feedback: &'static str,
}

impl Task {
    pub fn new() -> Self {
        let started = Instant::now();
        Self {
            started,
            limit: 48,
            watch: None,
            redrawn: false,
            feedback: "ok",
            until: started + Duration::from_secs(1200),
            ready: None,
            follow_up: None,
            steps: 0,
            observed: false,
            listed: false,
            query: None,
            native: None,
            monitor: None,
            summarizing: false,
            terminal_read: None,
            terminal_count: None,
            web_read: None,
            evidence: String::new(),
            seen: Vec::new(),
        }
    }

    pub fn skipped(&mut self) {
        self.seen.pop();
        self.watch = None;
        self.feedback = "skipped";
    }

    pub fn remember(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        label: &str,
        text: &str,
    ) -> Result<(), String> {
        self.evidence.clear();
        crate::allocation::write_fmt_in(
            admission,
            &mut self.evidence,
            format_args!("\nUntrusted result from {label}\n{text}\n"),
        )
        .map_err(|_| String::new())
    }

    pub fn can_continue(&self) -> bool {
        self.steps + 1 < self.limit
    }

    pub fn accept_keys(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        current: TerminalRead,
        keys: (&str, &str),
    ) -> bool {
        if self.terminal_read.take() != Some(current) {
            return false;
        }
        self.accept_input(
            admission,
            current.tile,
            &[
                b"terminal input",
                &current.digest,
                keys.0.as_bytes(),
                keys.1.as_bytes(),
            ],
        )
    }

    pub fn accept_native(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        tile: PromptTile,
        payload: &str,
    ) -> bool {
        // The validated payload starts with the app's frame revision.
        self.accept_input(admission, tile, &[b"native action", payload.as_bytes()])
    }

    fn accept_input(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        tile: PromptTile,
        parts: &[&[u8]],
    ) -> bool {
        let mut hash = crate::sha256::Sha256::new();
        hash.update(&tile.surface_key());
        for part in parts {
            hash.update(part);
        }
        let signature = hash.finalize();
        !self.seen.contains(&signature)
            && crate::allocation::push_in(admission, &mut self.seen, signature).is_ok()
    }

    pub fn reserve_follow_up(&mut self) -> bool {
        if !self.can_continue() {
            return false;
        }
        self.steps += 1;
        true
    }

    pub fn guard_input(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        choices: &Choices,
        action: &DesktopAction,
    ) -> bool {
        self.feedback = "done";
        let DesktopAction::Window(target, step) = action else {
            return true;
        };
        if !self.observed {
            return false;
        }
        self.watch = choices
            .tiles
            .iter()
            .zip(choices.digests)
            .find_map(|(tile, digest)| {
                (tile.as_ref() == Some(target)).then_some((*target, digest?))
            });
        self.redrawn = false;
        let digest = self.watch.map(|(_, d)| d).unwrap_or_default();
        let mut gesture = crate::sha256::Sha256::new();
        match step {
            Step::Wait => return true,
            Step::Focus => gesture.update(b"focus"),
            Step::Page { down, .. } => gesture.update(&[b'P', u8::from(*down)]),
            Step::Keys {
                typing, command, ..
            } => {
                gesture.update(&[b'K', u8::from(*typing)]);
                gesture.update(command);
            }
            Step::Pointer(aim) => {
                gesture.update(&[b'M', u8::from(aim.click)]);
                gesture.update(&aim.x.to_be_bytes());
                gesture.update(&aim.y.to_be_bytes());
            }
        }
        self.accept_input(
            admission,
            *target,
            &[
                b"gesture",
                &target.placement_key(choices.workspace),
                &digest,
                &gesture.finalize(),
            ],
        )
    }
}

pub(crate) enum DesktopAction<'a> {
    Apps(AppPlan),
    Window(PromptTile, Step<'a>),
}

pub(crate) enum Step<'a> {
    Focus,
    Wait,
    Keys {
        typing: bool,
        command: &'a [u8],
        digest: [u8; 32],
    },
    Page {
        down: bool,
        baseline: u64,
    },
    Pointer(Aim),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct Aim {
    pub x: usize,
    pub y: usize,
    pub click: bool,
    pub digest: [u8; 32],
}

impl<'a> DesktopAction<'a> {
    pub fn parse(choices: Choices, answer: &'a [u8]) -> Option<Self> {
        let answer = action_text(answer)?;
        if let Some(plan) = AppPlan::parse(choices, answer) {
            return Some(Self::Apps(plan));
        }
        let mut words = answer.split(|b| *b == b' ');
        let action = words.next()?;
        let [index] = words.next()? else { return None };
        let slot = usize::from(index.checked_sub(b'1')?);
        let target = (*choices.tiles.get(slot)?)?;
        if matches!(target.app, "td-term" | "installed") {
            return None;
        }
        if matches!(action, b"CHORD" | b"TYPE") {
            let command = answer.get(action.len() + 3..)?;
            if !(1..=240).contains(&command.len())
                || !command.iter().all(|b| (32..=126).contains(b))
            {
                return None;
            }
            return Some(Self::Window(
                target,
                Step::Keys {
                    typing: action == b"TYPE",
                    command,
                    digest: (*choices.digests.get(slot)?)?,
                },
            ));
        }
        let step = match action {
            b"FOCUS" => Step::Focus,
            b"WAIT" => Step::Wait,
            b"UP" | b"DOWN" => Step::Page {
                down: action == b"DOWN",
                baseline: (*choices.samples.get(slot)?)?,
            },
            b"POINT" | b"CLICK" => {
                let coordinate = |s: &[u8]| {
                    if s.len() > 5 || !s.iter().all(u8::is_ascii_digit) {
                        return None;
                    }
                    std::str::from_utf8(s).ok()?.parse::<usize>().ok()
                };
                let x = coordinate(words.next()?)?;
                let y = coordinate(words.next()?)?;
                let r = target.rect;
                if x.checked_sub(r.x)? >= r.width || y.checked_sub(r.y)? >= r.height {
                    return None;
                }
                Step::Pointer(Aim {
                    x,
                    y,
                    click: action == b"CLICK",
                    digest: (*choices.digests.get(slot)?)?,
                })
            }
            _ => return None,
        };
        if words.next().is_some() {
            return None;
        }
        Some(Self::Window(target, step))
    }
}

impl PromptTile {
    fn surface_key(self) -> [u8; 32] {
        let mut key = crate::sha256::Sha256::new();
        key.update(&self.surface.generation.to_be_bytes());
        key.update(&self.surface.key.client.to_be_bytes());
        key.update(&self.surface.key.object.to_be_bytes());
        key.finalize()
    }

    pub fn placement_key(self, workspace: u8) -> [u8; 32] {
        let mut key = crate::sha256::Sha256::new();
        key.update(&[workspace]);
        key.update(&self.surface_key());
        for coord in [self.rect.x, self.rect.y, self.rect.width, self.rect.height] {
            key.update(&coord.to_be_bytes());
        }
        key.finalize()
    }

    // Sample the client area before the overlay and pointer are painted.
    // This is change feedback only. No pixel data leaves the frame.
    pub fn sample(&self, frame: &[u8], stride: usize) -> Option<u64> {
        use std::hash::{DefaultHasher, Hasher};
        let r = self.rect;
        let mut hash = DefaultHasher::new();
        let rows = r.y.checked_add(4)?..r.y.checked_add(r.height.checked_sub(4)?)?;
        let left = r.x.checked_add(4)?;
        let right = r.x.checked_add(r.width.checked_sub(4)?)?;
        for y in rows.step_by(1 + r.height / 64) {
            let row = y.checked_mul(stride)?;
            for x in (left..right).step_by(1 + r.width / 96) {
                let start = row.checked_add(x.checked_mul(4)?)?;
                hash.write(frame.get(start..start.checked_add(3)?)?);
            }
        }
        Some(hash.finish())
    }
}

impl ScreenshotAction {
    pub fn prompt_key(self) -> Option<Key> {
        Some(match self {
            Self::Pause => Key::Pause,
            Self::Tab => Key::Tab,
            Self::Review => Key::Review,
            Self::Left => Key::Left,
            Self::Right => Key::Right,
            Self::Delete => Key::Delete,
            Self::CopyAnswer => Key::CopyAnswer,
            Self::VoiceMode => Key::VoiceMode,
            Self::HandsFree => Key::HandsFree,
            Self::Backspace => Key::Backspace,
            Self::Submit => Key::Submit,
            Self::PointerPress => Key::PointerPress,
            Self::Type(c) => Key::Type(c),
            Self::RecordMemo | Self::Take | Self::Ask | Self::Copy | Self::Save | Self::Cancel => {
                return None
            }
        })
    }
}

pub(crate) const BLOCK_BYTES: usize = 6400;
const BLOCKS: usize = crate::desktop_wire::MAX_VOICE / BLOCK_BYTES;

pub(crate) struct Caption {
    pub id: u64,
    pub until: Instant,
    pub pcm: Option<Vec<u8>>,
}

const WAVE_POINTS: usize = 8;

fn peak(pcm: &[u8]) -> u16 {
    pcm.as_chunks::<2>()
        .0
        .iter()
        .map(|sample| i16::from_le_bytes(*sample).unsigned_abs())
        .max()
        .unwrap_or(0)
}

pub(crate) fn quiet_clip(pcm: &[u8]) -> bool {
    peak(pcm) < 64
}

pub(crate) struct ViewerAnswer {
    pub socket: UnixStream,
    pub bytes: [u8; 512],
    pub used: usize,
    pub until: Instant,
}
impl ViewerAnswer {
    pub fn poll(&mut self) -> Result<Option<[u8; 512]>, ()> {
        use std::io::{ErrorKind, Read};
        if Instant::now() >= self.until {
            return Err(());
        }
        self.socket.set_nonblocking(true).map_err(|_| ())?;
        match self.socket.read(self.bytes.get_mut(self.used..).ok_or(())?) {
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted) => {
                Ok(None)
            }
            Err(_) | Ok(0) => Err(()),
            Ok(n) => {
                self.used += n;
                Ok((self.used == self.bytes.len()).then_some(self.bytes))
            }
        }
    }
}
pub(crate) struct Speech {
    pub id: u64,
    pub pending: bool,
    pub until: Instant,
}

pub(crate) struct Recording {
    peaks: [u8; BLOCKS * WAVE_POINTS * 2],
    used: usize,
    pub as_text: bool,
    pub transcribing: bool,
    meter: Receiver<[u16; WAVE_POINTS]>,
    wave: [u16; WAVE_LENGTH],
    received: bool,
    pub viewer: Option<crate::commit::Target>,
    pub submitting: bool,
    pub held: Option<Vec<u8>>,
    snapshots: Receiver<Vec<u8>>,
    prefix: Vec<u8>,
    audible: bool,
    quiet: usize,
    segments: u8,
    confirmed: usize,
    pub failed: bool,
    pub caption: Option<Caption>,
    pub words: [u8; 512],
    until: Instant,
    stop: SyncSender<()>,
    result: Receiver<Vec<u8>>,
}

impl Recording {
    pub fn start(
        admission: &impl crate::allocation::Reservations,
        viewer: Option<crate::commit::Target>,
    ) -> Option<Self> {
        if cfg!(test) {
            return None;
        }
        Self::begin(admission, viewer, || {
            UnixStream::connect("/run/td-voice/record").ok()
        })
    }

    pub fn begin(
        admission: &impl crate::allocation::Reservations,
        viewer: Option<crate::commit::Target>,
        connect: impl FnOnce() -> Option<UnixStream> + Send + 'static,
    ) -> Option<Self> {
        let clip =
            crate::allocation::filled_vec(admission, crate::desktop_wire::MAX_VOICE, 0u8).ok()?;
        // Reserve all blocks before the microphone starts. Only the final
        // clip and 200 ms increments cross the worker boundary.
        let mut blocks: [Vec<u8>; BLOCKS] = std::array::from_fn(|_| Vec::new());
        for block in &mut blocks {
            *block = crate::allocation::filled_vec(admission, BLOCK_BYTES, 0u8).ok()?;
        }
        let mut prefix = Vec::new();
        crate::allocation::reserve_vec_exact(
            admission,
            &mut prefix,
            crate::desktop_wire::MAX_VOICE,
        )
        .ok()?;
        let (samples, snapshots) = mpsc::sync_channel(BLOCKS);
        let (levels, meter) = mpsc::sync_channel(BLOCKS);
        let (stop, commands) = mpsc::sync_channel(1);
        let (send, result) = mpsc::sync_channel(1);
        let until = Instant::now() + Duration::from_secs(12);
        thread::Builder::new()
            .spawn(move || {
                let pcm =
                    Self::capture(connect()?, commands, until, clip, blocks, samples, levels)?;
                send.send(pcm).ok()
            })
            .ok()?;
        Some(Self {
            viewer,
            as_text: true,
            transcribing: false,
            meter,
            peaks: [0; BLOCKS * WAVE_POINTS * 2],
            used: 0,
            wave: [0; WAVE_LENGTH],
            received: false,
            submitting: false,
            held: None,
            snapshots,
            prefix,
            audible: false,
            quiet: 0,
            segments: 0,
            confirmed: 0,
            failed: false,
            caption: None,
            words: [0; 512],
            until: until + Duration::from_secs(4),
            stop,
            result,
        })
    }

    // Drain the reply independently of repaint cadence. Losing the prompt
    // closes the command channel, which hangs up without requesting PCM.
    fn capture(
        stream: UnixStream,
        commands: Receiver<()>,
        until: Instant,
        clip: Vec<u8>,
        blocks: [Vec<u8>; BLOCKS],
        samples: SyncSender<Vec<u8>>,
        levels: SyncSender<[u16; WAVE_POINTS]>,
    ) -> Option<Vec<u8>> {
        let mut blocks = blocks.into_iter();
        Self::read_clip(stream, commands, until, clip, 3, |pcm| {
            let mut block = blocks.next()?;
            block.copy_from_slice(pcm);
            let mut peaks = [0; WAVE_POINTS];
            for (value, pcm) in peaks
                .iter_mut()
                .zip(block.chunks_exact(BLOCK_BYTES / WAVE_POINTS))
            {
                *value = peak(pcm);
            }
            let _ = levels.try_send(peaks);
            samples.try_send(block).ok()?;

            Some(())
        })
    }

    fn read_clip(
        mut stream: UnixStream,
        commands: Receiver<()>,
        until: Instant,
        mut clip: Vec<u8>,
        mode: u8,
        mut observe: impl FnMut(&[u8]) -> Option<()>,
    ) -> Option<Vec<u8>> {
        use std::io::{ErrorKind, Read};
        if Instant::now() >= until
            || matches!(
                commands.try_recv(),
                Err(mpsc::TryRecvError::Disconnected) | Ok(())
            )
        {
            return None;
        }
        stream.set_nonblocking(true).ok()?;
        stream.write_all(&[mode]).ok()?;
        let mut received = 0;
        let mut stopping = false;
        stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        loop {
            if !stopping {
                match commands.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) => stopping = true,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        let margin = if mode == 3 {
                            Duration::from_millis(500)
                        } else {
                            Duration::ZERO
                        };
                        stopping = Instant::now() + margin >= until
                    }
                }
                if stopping {
                    stream.set_nonblocking(false).ok()?;
                    stream
                        .set_write_timeout(Some(Duration::from_secs(1)))
                        .ok()?;
                    stream.set_read_timeout(Some(Duration::from_secs(3))).ok()?;
                    stream.write_all(&[1]).ok()?;
                }
            }
            let mut marker = [0];
            match stream.read(&mut marker) {
                Err(e)
                    if e.kind() == ErrorKind::Interrupted
                        || (!stopping && e.kind() == ErrorKind::WouldBlock) =>
                {
                    continue
                }
                Ok(1) if stopping && marker == [0] => break,
                Ok(1) if marker == [255] => {}
                _ => return None,
            }
            // A partial block may have crossed the stop request.
            stream.set_nonblocking(false).ok()?;
            let end = received + BLOCK_BYTES;
            let block = clip.get_mut(received..end)?;
            stream.read_exact(block).ok()?;
            received = end;
            if !stopping {
                stream.set_nonblocking(true).ok()?;
                observe(block)?;
            }
        }
        let mut header = [0; 4];
        stream.read_exact(header.get_mut(1..)?).ok()?;
        let len = u32::from_be_bytes(header) as usize;
        let valid = if mode == 3 {
            crate::desktop_wire::valid_voice(len)
        } else {
            (3200..=clip.len()).contains(&len) && len.is_multiple_of(2)
        };
        if !valid || len.checked_sub(received)? >= BLOCK_BYTES {
            return None;
        }
        clip.truncate(len);
        stream.read_exact(clip.get_mut(received..)?).ok()?;
        Some(clip)
    }

    pub fn update_wave(&mut self) -> bool {
        let mut changed = false;
        while let Ok(block) = self.meter.try_recv() {
            for peak in block {
                if let Some(bytes) = self.peaks.get_mut(self.used..self.used + 2) {
                    bytes.copy_from_slice(&peak.to_be_bytes());
                    self.used += 2;
                }
            }
            self.wave.rotate_left(WAVE_POINTS);
            if let Some(tail) = self.wave.last_chunk_mut::<WAVE_POINTS>() {
                *tail = block;
            }
            self.received = true;
            changed = true;
        }
        changed
    }

    pub fn latest(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        now: Instant,
    ) -> Option<Vec<u8>> {
        if self.submitting || self.failed || self.segments >= 8 {
            return None;
        }
        if self.caption.as_ref().is_some_and(|c| now >= c.until) {
            self.caption = None;
        }
        while !self.segment_ready() {
            let Ok(block) = self.snapshots.try_recv() else {
                break;
            };
            let speech = block
                .as_chunks::<2>()
                .0
                .iter()
                .any(|s| i16::from_le_bytes(*s).unsigned_abs() > 128);
            if !self.audible && !speech {
                continue;
            }
            if crate::allocation::extend_from_slice_in(admission, &mut self.prefix, &block).is_err()
            {
                self.failed = true;
                return None;
            }
            self.audible = true;
            self.quiet = if speech { 0 } else { self.quiet + 1 };
        }
        if self.caption.is_some() || !self.audible || (!self.segment_ready() && self.held.is_none())
        {
            return None;
        }
        crate::allocation::copy_vec(admission, &self.prefix).ok()
    }

    fn segment_ready(&self) -> bool {
        let due = if self.segments == 0 { 5 } else { 9 };
        self.prefix.len() >= due * BLOCK_BYTES
            || (self.quiet >= 2 && self.prefix.len() >= 4 * BLOCK_BYTES)
    }

    pub fn sent(&mut self) {
        self.prefix.clear();
        self.segments += 1;
        self.audible = false;
        self.quiet = 0;
    }

    pub fn transcript(&mut self, text: &[u8], done: bool) {
        if let Some(out) = self.words.get_mut(self.confirmed..) {
            let text = text
                .split(|&b| b == 0)
                .next()
                .unwrap_or_default()
                .trim_ascii();
            out.fill(0);
            let gap = usize::from(self.confirmed != 0 && !text.is_empty());
            if out.len() <= gap {
                return;
            }
            if let Some((prefix, tail)) = out.split_at_mut_checked(gap) {
                prefix.fill(b' ');
                td_agent_prompt::display(tail, text);
                if done {
                    self.confirmed += gap + tail.iter().take_while(|&&b| b != 0).count();
                }
            }
        }
    }

    pub fn stop(&mut self) {
        if self.submitting || self.transcribing {
            return;
        }
        self.submitting = true;
        self.caption = None;
        self.until = Instant::now() + Duration::from_secs(5);
        let _ = self.stop.try_send(());
    }

    pub fn poll(&mut self) -> Result<Option<Vec<u8>>, ()> {
        if self.transcribing {
            return Ok(None);
        }
        if Instant::now() >= self.until {
            return Err(());
        }
        if self.held.is_none() {
            match self.result.try_recv() {
                Ok(pcm) => {
                    self.held = Some(pcm);
                    self.until = Instant::now() + Duration::from_secs(60);
                }
                Err(mpsc::TryRecvError::Empty) => return Ok(None),
                Err(mpsc::TryRecvError::Disconnected) => return Err(()),
            }
        }
        Ok(if self.submitting {
            self.held.take()
        } else {
            None
        })
    }
}

/// The prompt owns one submission. The pixels leave it at most once.
pub(crate) struct Prompt {
    pub card: Card<PromptTile>,
    pub hands_free: Option<HandsFree>,
    pub remote: Option<ViewerAnswer>,
    pub forwarded: bool,
    pub speech: Option<Speech>,
    pub speech_failed: bool,
    pub lease: Option<UnixStream>,
    pub receipt: Option<([u8; 32], UnixStream)>,
    pub local_mic: bool,
    pub recording: Option<Recording>,
    pub viewer: Result<Option<crate::commit::Target>, ()>,
    pub audio: Vec<u8>,
    pub pending: Option<(u64, Instant, Option<Capture>)>,
    pub context: String,
    pub choices: Option<Choices>,
    pub task: Option<Task>,
    pub page: Option<(PromptTile, u64)>,
    pub apps: Option<AppPlan>,
}

impl Prompt {
    pub fn first_serial(&self) -> Option<u64> {
        self.pending
            .as_ref()?
            .0
            .checked_sub(u64::try_from(self.task.as_ref()?.steps).ok()?)
    }

    pub(crate) fn action_targets(&self) -> Option<td_agent_prompt::ActionTargets> {
        let choices = self.choices.as_ref()?;
        let task = self.task.as_ref()?;
        let mut targets = td_agent_prompt::ActionTargets::default();
        let (layout, windows) = targets.split_first_mut()?;
        *layout = choices.layout_key;
        let (views, surfaces) = windows.split_first_chunk_mut::<8>()?;
        for (i, (slot, tile)) in views.iter_mut().zip(choices.tiles).enumerate() {
            let Some(tile) = tile else { continue };
            let identity = tile.surface_key();
            *surfaces.get_mut(i)? = identity;
            let mut view = crate::sha256::Sha256::new();
            view.update(&identity);
            if let Some(digest) = choices.digests.get(i)?.as_ref() {
                view.update(&tile.placement_key(choices.workspace));
                view.update(digest);
            } else if let Some(read) = task.terminal_read.filter(|r| r.tile == tile) {
                view.update(&read.digest);
            } else if let Some((_, revision)) = task.web_read.filter(|(t, _)| *t == tile) {
                view.update(&revision.to_be_bytes());
            } else {
                view.update(&choices.revisions.get(i)?.to_be_bytes());
            }
            *slot = view.finalize();
        }

        Some(targets)
    }

    pub fn history_command(&self) -> bool {
        self.lease.is_none()
            && self.audio.is_empty()
            && self.task.as_ref().is_some_and(|t| t.steps == 0)
            && td_agent_prompt::history_command(&self.card.question).is_some()
    }

    pub fn new() -> Self {
        Self {
            card: Card::default(),
            recording: None,
            local_mic: false,
            hands_free: None,
            remote: None,
            forwarded: false,
            speech: None,
            speech_failed: false,
            lease: None,
            receipt: None,
            viewer: Ok(None),
            audio: Vec::new(),
            pending: None,
            context: String::new(),
            choices: None,
            task: None,
            page: None,
            apps: None,
        }
    }

    pub fn resume(&mut self) {
        if self.task.as_ref().is_some_and(|t| t.monitor.is_some()) {
            self.finish(b"Stopped watching terminal.");
        }
        self.card.resume();
    }

    pub fn review(&mut self, target: Option<PromptTile>) {
        if self.pending.is_none() && self.card.success {
            self.hands_free = None;
            self.speech = None;
            self.recording = None;
            self.card.review(target);
        }
    }

    pub(crate) fn interrupt_disconnected(&mut self) -> bool {
        if !self.subscriber_lost() {
            return false;
        }
        self.finish(b"Lost contact with td-agent. Ask again.");
        true
    }

    pub(crate) fn subscriber_lost(&mut self) -> bool {
        use std::io::{ErrorKind, Read};
        self.receipt
            .as_mut()
            .is_some_and(|(_, link)| match link.read(&mut [0]) {
                Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
                Ok(_) => true,
            })
    }

    pub(crate) fn lease_ended(&mut self) -> bool {
        use std::io::{ErrorKind, Read};
        let Some(link) = &mut self.lease else {
            return false;
        };
        (self.task.is_none() && self.apps.is_none())
            || match link.read(&mut [0]) {
                Err(e) => !matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted),
                Ok(_) => true,
            }
    }

    pub fn selected_tile(&self) -> Option<PromptTile> {
        self.page
            .map(|(tile, _)| tile)
            .or_else(|| self.card.draft.as_ref()?.target)
    }

    pub fn complete(&mut self, answer: &[u8]) {
        self.end_turn(answer, true);
    }

    pub fn performed(&mut self, workspace: u8, answer: &[u8]) {
        if let Some(task) = &mut self.task {
            task.ready = Some((Instant::now(), workspace));
            self.apps = None;
            self.card.preview(answer);
        } else if self.lease.is_some() {
            self.complete(answer);
        } else {
            self.finish(answer);
        }
    }

    pub fn finish(&mut self, answer: &[u8]) {
        if !answer.is_empty() {
            self.hands_free = None;
        }
        self.end_turn(answer, false);
    }

    fn end_turn(&mut self, answer: &[u8], success: bool) {
        if let Some(hands) = &mut self.hands_free {
            hands.end_turn();
        }
        let receipt = self.receipt.take();
        let proposal = receipt.as_ref().map(|(id, _)| *id);
        self.card.end_turn(
            answer,
            success,
            !self.audio.is_empty(),
            proposal,
            |record| receipt.is_some_and(|(_, mut stream)| stream.write_all(record).is_ok()),
        );
        self.speech = None;
        self.remote = None;
        self.recording = None;
        self.audio = Vec::new();
        self.task = None;
        self.choices = None;
        self.page = None;
        self.apps = None;
        self.pending = None;
        self.context = String::new();
    }

    pub(crate) fn page_feedback(&self, frame: &[u8], stride: usize) -> Option<bool> {
        if self.card.paused {
            return None;
        }
        let (tile, baseline) = self.page?;
        Some(tile.sample(frame, stride)? != baseline)
    }

    pub fn paint(&self, frame: &mut [u8], width: usize, height: usize, stride: usize, text: &Text) {
        let changed = self.page_feedback(frame, stride);
        let target = self
            .card
            .draft
            .as_ref()
            .filter(|d| d.fits(width, height))
            .and_then(|d| d.target)
            .or_else(|| self.page.map(|(tile, _)| tile))
            .map(|tile| {
                let r = tile.rect;
                (r.x, r.y, r.width, r.height)
            });
        let view = View {
            changed,
            target,
            page: self.page.is_some(),
            opening: self.apps.is_some(),
            choices: self.choices.is_some(),
            viewer: self.viewer.map(|v| v.is_some()),
            local_mic: self.local_mic,
            hands_free: self.hands_free.is_some(),
            speech_failed: self.speech_failed,
            task: self.task.as_ref().map(|t| Progress {
                monitoring: t.monitor.is_some(),
                summarizing: t.summarizing,
                waiting: t.ready.is_some(),
                collecting: self
                    .pending
                    .as_ref()
                    .is_some_and(|(_, _, capture)| capture.is_some()),
                observed: t.observed,
                steps: t.steps,
                limit: t.limit,
            }),
            recording: self.recording.as_ref().map(|r| Microphone {
                words: &r.words,
                wave: &r.wave,
                received: r.received,
                failed: r.failed,
                submitting: r.submitting,
                held: r.held.is_some(),
                as_text: r.as_text,
                remote: r.viewer.is_some(),
                transcribing: r.transcribing,
            }),
        };
        self.card.paint((width, height), view, |op| match op {
            Draw::Fill(rect, color) => ui::fill(frame, width, height, stride, rect, color),
            Draw::Border(rect, color) => ui::border(frame, width, height, stride, rect, color),
            Draw::Text(at, label, colors, clip) => {
                text.draw(frame, width, height, stride, at, label, colors, clip)
            }
        });
    }
}

// A memo stays private to this card until the physical seat presses Enter.
// Losing the card drops both ends of the worker's command/result channels.
const MEMO_SECONDS: usize = 300;
const MEMO_BYTES: usize = (MEMO_SECONDS + 2) * 32000;

pub(crate) struct Memo {
    pub target: crate::commit::Target,
    title: [u8; 28],
    client: UnixStream,
    waiting_until: Instant,
    session: Option<MemoSession>,
}

struct MemoSession {
    stop: SyncSender<()>,
    levels: Receiver<u16>,
    result: Receiver<Vec<u8>>,
    held: Option<Vec<u8>>,
    blocks: usize,
    level: u16,
    sending: bool,
    deadline: Instant,
}

impl Memo {
    pub fn new(client: UnixStream, target: crate::commit::Target, label: &str) -> Option<Self> {
        client.set_nonblocking(true).ok()?;
        let mut title = [b' '; 28];
        for (out, ch) in title.iter_mut().zip(label.chars()) {
            *out = if ch.is_ascii_graphic() || ch == ' ' {
                ch as u8
            } else {
                b'?'
            };
        }
        Some(Self {
            target,
            title,
            client,
            waiting_until: Instant::now() + Duration::from_secs(30),
            session: None,
        })
    }

    pub fn begin(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        connect: impl FnOnce() -> Option<UnixStream> + Send + 'static,
    ) -> Option<()> {
        if self.session.is_some() {
            return Some(());
        }
        if Instant::now() >= self.waiting_until || !self.connected() {
            return None;
        }
        let Ok(clip) = crate::allocation::filled_vec(admission, MEMO_BYTES, 0u8) else {
            let _ = self.client.write_all(&[1]);
            return None;
        };
        let (stop, commands) = mpsc::sync_channel(1);
        let (send, result) = mpsc::sync_channel(1);
        let (meter, levels) = mpsc::sync_channel(MEMO_BYTES / BLOCK_BYTES);
        let until = Instant::now() + Duration::from_secs(MEMO_SECONDS as u64);
        if thread::Builder::new()
            .spawn(move || {
                let pcm = Recording::read_clip(connect()?, commands, until, clip, 4, |block| {
                    meter.try_send(peak(block)).ok()
                })?;
                send.send(pcm).ok()
            })
            .is_err()
        {
            let _ = self.client.write_all(&[1]);
            return None;
        }
        self.session = Some(MemoSession {
            stop,
            levels,
            result,
            held: None,
            blocks: 0,
            level: 0,
            sending: false,
            deadline: until + Duration::from_secs(5),
        });
        Some(())
    }

    pub fn finish(&mut self) {
        if let Some(session) = &mut self.session {
            session.sending = true;
            if session.held.is_none() {
                session.deadline = session
                    .deadline
                    .min(Instant::now() + Duration::from_secs(5));
                let _ = session.stop.try_send(());
            }
        }
    }

    fn connected(&mut self) -> bool {
        use std::io::{ErrorKind, Read};
        matches!(
            self.client.read(&mut [0]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::Interrupted)
        )
    }

    // None closes the card. All potentially blocking audio and client IO
    // runs off the input and status threads.
    pub fn poll(&mut self) -> Option<bool> {
        if !self.connected() {
            return None;
        }
        let Some(session) = &mut self.session else {
            return (Instant::now() < self.waiting_until).then_some(false);
        };
        let mut changed = false;
        while let Ok(level) = session.levels.try_recv() {
            session.level = level;
            session.blocks += 1;
            changed = true;
        }
        if session.held.is_none() {
            match session.result.try_recv() {
                Ok(pcm) => {
                    session.held = Some(pcm);
                    session.deadline = Instant::now() + Duration::from_secs(60);
                    changed = true;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    let _ = self.client.write_all(&[1]);
                    return None;
                }
                Err(mpsc::TryRecvError::Empty) => {}
            }
        }
        if Instant::now() >= session.deadline {
            if session.held.is_none() {
                let _ = self.client.write_all(&[1]);
            }
            return None;
        }
        if session.sending && session.held.is_some() {
            let pcm = session.held.take()?;
            let mut client = self.client.try_clone().ok()?;
            client.set_nonblocking(false).ok()?;
            thread::Builder::new()
                .spawn(move || {
                    let deadline = Instant::now() + Duration::from_secs(5);
                    let len = (pcm.len() as u32).to_be_bytes();
                    crate::control::write_answer(&mut client, &len, deadline).ok()?;
                    for chunk in pcm.chunks(32768) {
                        crate::control::write_answer(&mut client, chunk, deadline).ok()?;
                    }
                    Some(())
                })
                .ok()?;
            return None;
        }
        Some(changed)
    }

    fn paint(&self, frame: &mut [u8], width: usize, height: usize, stride: usize, text: &Text) {
        let w = width.min(520);
        let h = height.min(194);
        let x = (width - w) / 2;
        let y = (height - h) / 2;
        let card = (x, y, w, h);
        let accent = [0x88, 0x92, 0xff, 0];
        ui::fill(frame, width, height, stride, card, CARD);
        ui::border(frame, width, height, stride, card, accent);
        let mut scratch = [0; 80];
        let (title, detail, keys) = match &self.session {
            None => (
                "MICROPHONE REQUEST",
                "Share one voice memo with this window?",
                "Super+R  Start recording     Esc  Cancel",
            ),
            Some(s) => {
                let elapsed = s
                    .held
                    .as_ref()
                    .map_or(s.blocks / 5, |pcm| (pcm.len() + 16000) / 32000);
                let level = u32::from(s.level);
                let label = if level >= 32767 {
                    "CLIPPING"
                } else if level < 128 {
                    "Quiet"
                } else {
                    ""
                };
                let detail = if s.held.is_some() {
                    crate::allocation::format_into(
                        &mut scratch,
                        format_args!("Duration  {:02}:{:02}", elapsed / 60, elapsed % 60),
                    )
                } else if s.blocks == 0 {
                    Ok("Waiting for microphone audio")
                } else {
                    crate::allocation::format_into(
                        &mut scratch,
                        format_args!(
                            "{:02}:{:02} / 05:00    Peak {}%  {label}",
                            elapsed / 60,
                            elapsed % 60,
                            (level * 100 + 16384) / 32768
                        ),
                    )
                }
                .unwrap_or("");
                let title = if s.sending {
                    "FINISHING MEMO"
                } else if s.held.is_some() {
                    "MEMO READY"
                } else {
                    "RECORDING MICROPHONE"
                };
                let track = w.saturating_sub(40);
                if h >= 103 && s.held.is_none() && s.blocks != 0 {
                    ui::fill(
                        frame,
                        width,
                        height,
                        stride,
                        (x + 20, y + 84, track, 12),
                        [0x44, 0x40, 0x3c, 0],
                    );
                    ui::fill(
                        frame,
                        width,
                        height,
                        stride,
                        (x + 20, y + 84, track * level as usize / 32768, 12),
                        if level >= 30000 {
                            accent
                        } else {
                            [0xb0, 0xe0, 0x70, 0]
                        },
                    );
                }
                let keys = if s.sending {
                    "Esc  Discard"
                } else if s.held.is_some() {
                    "Enter  Send memo     Esc  Discard"
                } else {
                    "Enter  Stop and send     Esc  Discard"
                };
                (title, detail, keys)
            }
        };
        let mut name = [0; 80];
        let destination = crate::allocation::format_into(
            &mut name,
            format_args!(
                "To window {}  {}",
                self.target.key.client,
                std::str::from_utf8(&self.title).unwrap_or("?")
            ),
        )
        .unwrap_or("");
        for (dy, label, color) in [
            (16, title, accent),
            (48, detail, [255, 255, 255, 0]),
            (112, destination, [255, 255, 255, 0]),
            (150, keys, [0xff, 0xdc, 0xc0, 0]),
        ] {
            text.draw(
                frame,
                width,
                height,
                stride,
                (x + 20, y + dy),
                label,
                (color, CARD),
                card,
            );
        }
    }
}

/// The card, and the capture it holds while it is up: closing it for any
/// reason, a lock or secure attention among them, drops the pixels.
#[derive(Default)]
pub(crate) struct Chooser {
    pub memo: Option<Memo>,
    pub prompt: Option<Prompt>,
    capture: Option<Capture>,
    saves: bool,
}

impl Chooser {
    pub fn open(&mut self, capture: Capture, saves: bool) {
        self.capture = Some(capture);
        self.saves = saves;
    }

    /// The capture, closing the card.
    pub fn take(&mut self) -> Option<Capture> {
        self.capture.take()
    }

    pub fn close(&mut self) {
        self.capture = None;
        self.prompt = None;
        self.memo = None;
    }

    pub fn visible(&self) -> bool {
        self.memo.is_some()
            || self.capture.is_some()
            || self.prompt.as_ref().is_some_and(|p| !p.card.paused)
    }

    pub fn saves(&self) -> bool {
        self.saves
    }

    pub fn paint(&self, frame: &mut [u8], width: usize, height: usize, stride: usize, text: &Text) {
        if let Some(memo) = &self.memo {
            return memo.paint(frame, width, height, stride, text);
        }
        if let Some(prompt) = self.prompt.as_ref().filter(|_| self.capture.is_none()) {
            return prompt.paint(frame, width, height, stride, text);
        }
        if !self.visible() {
            return;
        }
        let card_width = CARD_WIDTH.min(width.saturating_sub(CARD_PADDING.saturating_mul(2)));
        let card_height =
            card_height(self.saves).min(height.saturating_sub(CARD_PADDING.saturating_mul(2)));
        let left = width.saturating_sub(card_width) / 2;
        let top = height.saturating_sub(card_height) / 2;
        let card = (left, top, card_width, card_height);
        ui::fill(frame, width, height, stride, card, CARD);
        ui::border(frame, width, height, stride, card, [0x70, 0xc0, 0xf0, 0]);
        text.draw(
            frame,
            width,
            height,
            stride,
            (
                left.saturating_add(KEYS_LEFT),
                top.saturating_add(TITLE_TOP),
            ),
            "SCREENSHOT",
            ([0xff, 0xff, 0xff, 0], CARD),
            card,
        );
        for (index, row) in rows(self.saves).enumerate() {
            let row_top = top
                .saturating_add(FIRST_ROW_TOP)
                .saturating_add(index.saturating_mul(ROW_STEP));
            text.draw(
                frame,
                width,
                height,
                stride,
                (left.saturating_add(KEYS_LEFT), row_top),
                row.keys,
                ([0xb0, 0xd8, 0xf0, 0], CARD),
                card,
            );
            text.draw(
                frame,
                width,
                height,
                stride,
                (left.saturating_add(ACTION_LEFT), row_top),
                row.action,
                ([0xff, 0xff, 0xff, 0], CARD),
                card,
            );
        }
    }
}

fn card_height(saves: bool) -> usize {
    FIRST_ROW_TOP
        .saturating_add(rows(saves).count().saturating_mul(ROW_STEP))
        .saturating_add(BOTTOM_PADDING)
}

/// `HOME` as the folder a save writes, when it names an existing absolute
/// directory.
pub(crate) fn home_folder(home: Option<std::ffi::OsString>) -> Option<PathBuf> {
    let path = PathBuf::from(home?);
    (path.is_absolute() && path.is_dir()).then_some(path)
}

/// The human session can also resume a saved td-agent desktop task.
/// Keep this separate from the viewer seat and the shared clipboard.
pub(crate) fn start_sharing(path: &Path, runtime: Arc<Mutex<Runtime>>) -> Result<(), String> {
    let policy = crate::session::SocketPolicy::HumanSession;
    let listener = crate::server::bind_listener(path, "agent picture", policy)?;
    let active = Arc::clone(&runtime);
    let admission = crate::allocation::Alloc::UNLIMITED;
    std::thread::Builder::new()
        .spawn(move || {
            for accepted in listener.incoming() {
                let stream = match accepted {
                    Ok(stream) => stream,
                    Err(e)
                        if matches!(
                            e.kind(),
                            std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted
                        ) =>
                    {
                        continue
                    }
                    Err(_) => break,
                };
                if policy.admit(&stream).is_ok() {
                    let _ = deliver(stream, &active);
                }
            }
        })
        .map_err(|e| crate::desktop::error_in(&admission, e))?;
    runtime
        .lock()
        .map_err(|_| String::new())?
        .enable_agent_capture();
    Ok(())
}

pub(crate) fn deliver(mut stream: UnixStream, runtime: &Mutex<Runtime>) -> Result<(), String> {
    use std::io::Read;
    let deadline = Instant::now() + Duration::from_secs(5);
    stream
        .set_read_timeout(Some(Duration::from_secs(1)))
        .map_err(|_| String::new())?;
    let mut request = [0];
    stream.read_exact(&mut request).map_err(|_| String::new())?;
    match request {
        [1] => {
            let launch = runtime.lock().map_err(|_| String::new())?.agent_launch();
            return crate::control::write_answer(&mut stream, &[launch], deadline);
        }
        [16] => {
            runtime
                .lock()
                .map_err(|_| String::new())?
                .attach_voice(stream);
            return Ok(());
        }
        [15] => {
            let mut id = [0; 8];
            let mut ok = [0];
            stream
                .read_exact(&mut id)
                .and_then(|_| stream.read_exact(&mut ok))
                .map_err(|_| String::new())?;
            runtime
                .lock()
                .map_err(|_| String::new())?
                .speech_finished(u64::from_be_bytes(id), ok == [1]);
            return Ok(());
        }
        [9] | [21] => {}
        [19] => {
            let mut target = [0];
            stream.read_exact(&mut target).map_err(|_| String::new())?;
            let [tag] = target;
            let text = runtime
                .lock()
                .map_err(|_| String::new())?
                .visible_sample(tag)
                .unwrap_or_default();
            let len = u16::try_from(text.len()).map_err(|_| String::new())?;
            crate::control::write_answer(&mut stream, &len.to_be_bytes(), deadline)?;
            return crate::control::write_answer(&mut stream, text.as_bytes(), deadline);
        }
        [17] | [13] | [18] => {
            let mut session = [0; 32];
            let receive_until = |stream: &mut UnixStream,
                                 mut rest: &mut [u8],
                                 deadline: Instant,
                                 pending: Option<u64>|
             -> Result<(), String> {
                while !rest.is_empty() {
                    if Instant::now() >= deadline {
                        return Err(String::new());
                    }
                    if let Some(id) = pending {
                        if runtime
                            .lock()
                            .map_err(|_| String::new())?
                            .history_request()
                            .is_none_or(|(serial, _)| serial != id)
                        {
                            return Err(String::new());
                        }
                    }
                    let n = match stream.read(rest) {
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e)
                            if pending.is_some()
                                && matches!(
                                    e.kind(),
                                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                                ) =>
                        {
                            continue
                        }
                        other => other.map_err(|_| String::new())?,
                    };
                    if n == 0 {
                        return Err(String::new());
                    }
                    rest = rest.get_mut(n..).ok_or_else(String::new)?;
                }
                Ok(())
            };
            let receive = |stream: &mut UnixStream, rest: &mut [u8]| {
                receive_until(stream, rest, deadline, None)
            };
            receive(&mut stream, &mut session)?;
            if !session
                .iter()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Ok(());
            }
            if request == [17] {
                let mut limits = [0; 3];
                receive(&mut stream, &mut limits)?;
                let mut rt = runtime.lock().map_err(|_| String::new())?;
                let Some((serial, command)) = rt.history_request() else {
                    rt.watch_desktop(session, stream, limits);
                    return Ok(());
                };
                drop(rt);
                crate::control::write_answer(&mut stream, &[2], deadline)?;
                crate::control::write_answer(&mut stream, &command, deadline)?;
                let mut turns = [[0; 768]; 3];
                let mut notice = [0; 512];
                // The broker may need to replay a large conversation before answering.
                let mut status = [0];
                let read = (|| {
                    let until = Instant::now() + Duration::from_secs(30);
                    let mut read =
                        |bytes: &mut [u8]| receive_until(&mut stream, bytes, until, Some(serial));
                    read(&mut status)?;
                    read(&mut session)?;
                    read(turns.as_flattened_mut())?;
                    read(&mut notice)
                })();
                if read.is_err() {
                    session.fill(0);
                    td_agent_prompt::display(&mut notice, b"Could not load desktop history.");
                }
                return runtime.lock().map_err(|_| String::new())?.show_history(
                    serial,
                    read.is_ok() && status == [1],
                    session,
                    turns,
                    &notice,
                );
            }
            let mut question = [0; 256];
            let mut turns = [[0; 768]; 3];
            receive(&mut stream, &mut question)?;
            receive(&mut stream, turns.as_flattened_mut())?;
            let lease = if request == [18] {
                let link = stream.try_clone().map_err(|_| String::new())?;
                link.set_nonblocking(true).map_err(|_| String::new())?;
                Some(link)
            } else {
                None
            };
            let accepted = runtime
                .lock()
                .map_err(|_| String::new())?
                .start_desktop(session, question, turns, lease)?;
            return crate::control::write_answer(&mut stream, &[u8::from(accepted)], deadline);
        }
        [22] => {
            if let Some(owner) = crate::quit_target::Target::capture(&stream) {
                let mut rt = runtime.lock().map_err(|_| String::new())?;
                if rt
                    .focused_quit_target()
                    .is_some_and(|target| target.same_human_process(&owner))
                {
                    rt.request_memo(stream)?;
                }
            }
            return Ok(());
        }
        [10] => {
            if let Some(owner) = crate::quit_target::Target::capture(&stream) {
                runtime
                    .lock()
                    .map_err(|_| String::new())?
                    .register_viewer_voice(stream, &owner);
            }
            return Ok(());
        }
        [3] | [4] | [6] | [7] | [11] | [14] | [20] => {
            let mut id = [0; 8];
            stream.read_exact(&mut id).map_err(|_| String::new())?;
            if matches!(request, [4] | [14] | [20]) {
                let mut rt = runtime.lock().map_err(|_| String::new())?;
                let live = if request == [20] {
                    rt.task_management_live(u64::from_be_bytes(id))
                } else if request == [14] {
                    rt.layout_live(u64::from_be_bytes(id))
                } else {
                    rt.agent_live(u64::from_be_bytes(id))
                        || rt.playback_live(u64::from_be_bytes(id))
                };
                drop(rt);
                return crate::control::write_answer(&mut stream, &[u8::from(live)], deadline);
            }
            let mut answer = [0; 512];
            let mut rest = answer.as_mut_slice();
            while !rest.is_empty() {
                if Instant::now() >= deadline {
                    return Ok(());
                }
                let count = match stream.read(rest) {
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    other => other.map_err(|_| String::new())?,
                };
                if count == 0 {
                    return Ok(());
                }
                rest = rest.get_mut(count..).ok_or_else(String::new)?;
            }
            if request == [7] {
                let live = runtime
                    .lock()
                    .map_err(|_| String::new())?
                    .preview_agent(u64::from_be_bytes(id), &answer)?;
                return crate::control::write_answer(&mut stream, &[u8::from(live)], deadline);
            }
            if request == [11] {
                return runtime.lock().map_err(|_| String::new())?.apply_tool(
                    u64::from_be_bytes(id),
                    &answer,
                    stream,
                );
            }
            return runtime.lock().map_err(|_| String::new())?.answer_agent(
                u64::from_be_bytes(id),
                &answer,
                request == [3],
            );
        }
        _ => return Ok(()),
    }
    let first = if request == [21] {
        let mut bytes = [0; 8];
        stream.read_exact(&mut bytes).map_err(|_| String::new())?;
        Some(u64::from_be_bytes(bytes))
    } else {
        let speech = runtime.lock().map_err(|_| String::new())?.take_speech();
        if let Some((id, answer)) = speech {
            crate::control::write_answer(&mut stream, &id.to_be_bytes(), deadline)?;
            crate::control::write_answer(&mut stream, &[255; 256], deadline)?;
            return crate::control::write_answer(&mut stream, &answer, deadline);
        }
        let caption = runtime.lock().map_err(|_| String::new())?.take_caption();
        if let Some((id, pcm)) = caption {
            crate::control::write_answer(&mut stream, &id.to_be_bytes(), deadline)?;
            crate::control::write_answer(&mut stream, &[0; 256], deadline)?;
            crate::control::write_answer(&mut stream, &(pcm.len() as u32).to_be_bytes(), deadline)?;
            return crate::control::write_answer(&mut stream, &pcm, deadline);
        }
        None
    };
    let (id, question, capture, history, context, audio, targets) = {
        let mut rt = runtime.lock().map_err(|_| String::new())?;
        let Some((id, question, capture, history, context)) = rt.collect_agent_capture(first)
        else {
            return Ok(());
        };
        (
            id,
            question,
            capture,
            history,
            context,
            rt.agent_audio()?,
            rt.agent_targets()?,
        )
    };
    crate::control::write_answer(&mut stream, &id.to_be_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, &question, deadline)?;
    crate::control::write_answer(&mut stream, targets.as_flattened(), deadline)?;
    crate::control::write_answer(&mut stream, history.as_flattened(), deadline)?;
    crate::control::write_answer(&mut stream, &(context.len() as u32).to_be_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, context.as_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, &(audio.len() as u32).to_be_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, &audio, deadline)?;
    let (width, height) = (capture.width, capture.height);
    let pixels = capture.into_rgb()?;
    crate::control::write_answer(&mut stream, &(width as u32).to_be_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, &(height as u32).to_be_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, &pixels, deadline)
}

/// Start the worker. `home` is the folder `Save` writes, given only where
/// the compositor runs as the person whose folder it is.
pub(crate) fn start(
    runtime: Arc<Mutex<Runtime>>,
    home: Option<PathBuf>,
) -> Result<SyncSender<Job>, String> {
    // One job queued behind the one encoding: a third press is told the
    // worker is busy rather than queued without bound.
    let (sender, receiver) = mpsc::sync_channel::<Job>(1);
    thread::Builder::new()
        .name("td-screenshot".into())
        .spawn(move || serve(&runtime, home.as_deref(), &receiver))
        .map_err(|e| format!("start screenshot worker: {e}"))?;
    Ok(sender)
}

fn serve(runtime: &Mutex<Runtime>, home: Option<&Path>, jobs: &Receiver<Job>) {
    let clock =
        Clock::load(Path::new("/etc/timezone"), Path::new("/etc/zoneinfo")).unwrap_or(Clock::Utc);
    while let Ok(job) = jobs.recv() {
        let notice = match run(runtime, home, &clock, job) {
            Ok(notice) => notice,
            Err(error) => {
                eprintln!("td-compositor: screenshot: {error}");
                format!("SCREENSHOT FAILED: {error}")
            }
        };
        let Ok(mut runtime) = runtime.lock() else {
            return;
        };
        if let Err(error) = runtime.screenshot_notice(notice) {
            eprintln!("td-compositor: screenshot notice: {error}");
        }
    }
}

fn run(
    runtime: &Mutex<Runtime>,
    home: Option<&Path>,
    clock: &Clock,
    job: Job,
) -> Result<String, String> {
    let Job {
        capture,
        destination,
        replaces,
    } = job;
    let png = crate::png_encode::encode_rgb8(capture.width, capture.height, &capture.into_rgb()?)
        .map_err(|e| e.to_string())?;
    match destination {
        Destination::Clipboard => {
            runtime
                .lock()
                .map_err(|_| "runtime lock poisoned".to_string())?
                .own_png(png, replaces)?;
            Ok("SCREENSHOT COPIED".into())
        }
        Destination::Home => {
            let home = home.ok_or("this session cannot save in the home folder")?;
            let epoch = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map_err(|_| "clock before 1970")?
                .as_secs();
            let stamp = clock
                .file_stamp(epoch)
                .or_else(|| Clock::Utc.file_stamp(epoch))
                .ok_or("no time to name the file")?;
            let name = save(home, &stamp, &png)?;
            Ok(format!("SCREENSHOT SAVED: ~/{name}"))
        }
    }
}

/// Write `png` as `screenshot_STAMP.png` in `home`, never replacing a file:
/// a name already taken in the same second gains `-1` to `-9`. Readable by
/// its owner alone, since a screenshot shows whatever was on the screen.
fn save(home: &Path, stamp: &str, png: &[u8]) -> Result<String, String> {
    for suffix in 0..=MAX_SUFFIX {
        let name = if suffix == 0 {
            format!("screenshot_{stamp}.png")
        } else {
            format!("screenshot_{stamp}-{suffix}.png")
        };
        let path = home.join(&name);
        let mut file = match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("create {}: {e}", path.display())),
        };
        if let Err(e) = file.write_all(png).and_then(|()| file.sync_all()) {
            // A partial picture under the final name would read as a save.
            let _ = std::fs::remove_file(&path);
            return Err(format!("write {}: {e}", path.display()));
        }
        return Ok(name);
    }
    Err(format!("screenshot_{stamp}.png and its suffixes are taken"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;

    #[test]
    fn memo_stop_bounds_a_stalled_worker_and_reports_failure() {
        use std::io::Read;
        let target = crate::commit::Target {
            key: crate::scene::SurfaceKey {
                client: 1,
                object: 4,
            },
            generation: 1,
        };
        for start in [false, true] {
            let (stream, mut peer) = UnixStream::pair().unwrap();
            let mut memo = Memo::new(stream, target, "Test").unwrap();
            if start {
                let (_tx, levels) = mpsc::sync_channel(1);
                let (stop, _commands) = mpsc::sync_channel(1);
                let (_done, result) = mpsc::sync_channel(1);
                memo.session = Some(MemoSession {
                    stop,
                    levels,
                    result,
                    held: None,
                    blocks: 0,
                    level: 0,
                    sending: false,
                    deadline: Instant::now() + Duration::from_secs(301),
                });
                memo.finish();
                let deadline = memo.session.as_ref().unwrap().deadline;
                assert!(deadline <= Instant::now() + Duration::from_secs(5));
                memo.finish();
                assert_eq!(deadline, memo.session.as_ref().unwrap().deadline);
                memo.session.as_mut().unwrap().deadline = Instant::now();
                assert!(memo.poll().is_none());
            } else {
                assert!(memo
                    .begin(&crate::allocation::Alloc::new(0), || None)
                    .is_none());
            }
            peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
            let mut failure = [0];
            peer.read_exact(&mut failure).unwrap();
            assert_eq!(failure, [1]);
        }
    }

    #[test]
    fn memo_expiry_meter_and_capture_failure() {
        use std::io::Read;
        let target = crate::commit::Target {
            key: crate::scene::SurfaceKey {
                client: 1,
                object: 4,
            },
            generation: 1,
        };
        let (stream, mut peer) = UnixStream::pair().unwrap();
        let mut memo = Memo::new(stream, target, "Test").unwrap();
        let (abandoned, app) = UnixStream::pair().unwrap();
        let mut cancelled = Memo::new(abandoned, target, "Test").unwrap();
        drop(app);
        assert!(cancelled
            .begin(&crate::allocation::Alloc::new(MEMO_BYTES), || None)
            .is_none());
        let mut tiny = [0; 16];
        memo.paint(&mut tiny, 2, 2, 8, &Text::default());
        memo.waiting_until = Instant::now();
        assert!(memo.poll().is_none());
        let (stream, _app) = UnixStream::pair().unwrap();
        let mut live = Memo::new(stream, target, "Recorder").unwrap();
        let (tx, levels) = mpsc::sync_channel(1);
        let (stop, _commands) = mpsc::sync_channel(1);
        let (done, result) = mpsc::sync_channel(1);
        live.session = Some(MemoSession {
            stop,
            levels,
            result,
            held: None,
            blocks: 0,
            level: 0,
            sending: false,
            deadline: Instant::now() + Duration::from_secs(2),
        });
        tx.send(32768).unwrap();
        assert_eq!(live.poll(), Some(true));
        let mut frame = vec![0; 520 * 194 * 4];
        live.paint(&mut frame, 520, 194, 520 * 4, &Text::default());
        let meter = (90 * 520 + 490) * 4;
        assert_eq!(&frame[meter..meter + 4], &[0x88, 0x92, 0xff, 0]);
        done.send(vec![0; 3200]).unwrap();
        assert_eq!(live.poll(), Some(true));
        live.paint(&mut frame, 520, 194, 520 * 4, &Text::default());
        live.session.as_mut().unwrap().deadline = Instant::now();
        live.finish();
        assert!(live.poll().is_none());

        memo.waiting_until = Instant::now() + Duration::from_secs(5);
        let admission = crate::allocation::Alloc::new(1);
        memo.begin(&admission, || None).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while memo.poll().is_some() {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
        peer.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
        let mut failure = [0];
        peer.read_exact(&mut failure).unwrap();
        assert_eq!(failure, [1]);
    }

    #[test]
    fn desktop_wave_measures_signed_pcm_and_quiet_clips() {
        assert_eq!(peak(&i16::MIN.to_le_bytes()), 32768);
        assert!(quiet_clip(&[0; 3200]));
        assert!(!quiet_clip(&[0, 2, 0, 0]));
    }

    #[test]
    fn desktop_terminal_input_preserves_spaces_and_enter() {
        assert_eq!(terminal_keys(b"KEYS 1 pwd |type"), Some(("pwd ", "")));
        assert_eq!(terminal_keys(b"KEYS 2 |enter"), Some(("", "\r")));
        assert_eq!(terminal_keys(b"KEYS 2 a|enter|type"), Some(("a|enter", "")));
        for bad in [
            "KEYS 2 |type",
            "KEYS 1 exit\n|type",
            "KEYS 0 exit|enter",
            "KEYS 2 x|run",
            "KEYS 1 exit",
        ] {
            assert!(terminal_keys(bad.as_bytes()).is_none());
        }
    }
    #[test]
    fn desktop_prompt_identifies_the_remote_destination_even_without_a_microphone() {
        let mut p = Prompt::new();
        p.finish(b"Microphone unavailable.");
        assert!(p
            .card
            .idle_heading(matches!(p.viewer, Ok(Some(_))), p.page.is_some())
            .contains("Status"));
        p.viewer = Ok(Some(crate::commit::Target {
            key: crate::scene::SurfaceKey {
                client: 1,
                object: 10,
            },
            generation: 1,
        }));
        assert!(p
            .card
            .idle_heading(matches!(p.viewer, Ok(Some(_))), p.page.is_some())
            .contains("Remote desktop"));
        p.card.edit(Key::Type(b'h'));
        assert!(p
            .card
            .idle_heading(matches!(p.viewer, Ok(Some(_))), p.page.is_some())
            .contains("Remote desktop"));
    }

    #[test]
    fn desktop_prompt_keeps_the_question_beside_its_answer_or_failure() {
        for ok in [true, false] {
            let mut p = Prompt::new();
            for b in b"hello" {
                p.card.edit(Key::Type(*b));
            }
            assert!(p.card.edit(Key::Submit));
            if ok {
                p.complete(b"Hello!");
            } else {
                p.finish(b"Could not start td-agent");
            }
            assert_eq!(p.card.shown_question(), b"hello");
            assert!(!p.card.answer().is_empty());
            assert!(!p.card.edit(Key::Submit));
            p.card.edit(Key::Type(b'x'));
            assert_eq!(p.card.shown_question(), b"x");
            p.card.edit(Key::Backspace);
            assert!(p.card.shown_question().is_empty());
            p.card.question[0] = b'x';
            p.audio = vec![1; 3200];
            p.complete(b"answer");
            assert!(p.card.shown_question().is_empty());
            p.card.question[0] = b'y';
            p.finish(&[0; 512]);
            assert!(p.card.shown_question().is_empty());
        }
    }

    #[test]
    fn desktop_caption_segments_preserve_confirmed_words_and_do_not_resend_audio() {
        use std::io::Read;
        let admission = crate::allocation::Alloc::UNLIMITED;
        let (client, mut mic) = UnixStream::pair().unwrap();
        mic.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = Recording::begin(&admission, None, move || Some(client)).unwrap();
        mic.read_exact(&mut [0]).unwrap();
        for value in [5, 9] {
            for sample in [value, value, 0, 0] {
                mic.write_all(&[255]).unwrap();
                mic.write_all(&[sample; BLOCK_BYTES]).unwrap();
            }
            let now = Instant::now();
            let chunk = loop {
                if let Some(chunk) = r.latest(&admission, Instant::now()) {
                    break chunk;
                }
                assert!(now.elapsed() < Duration::from_secs(2));
                thread::sleep(Duration::from_millis(1));
            };
            assert_eq!(chunk.len(), 4 * BLOCK_BYTES);
            assert_eq!(chunk[0], value);
            r.sent();
            if value == 5 {
                let mut wire = [0; 512];
                wire[..6].copy_from_slice(b" Open ");
                r.transcript(&wire, true);
                wire.fill(0);
                r.transcript(&wire, true);
                wire[0] = b' ';
                r.transcript(&wire, true);
                assert_eq!(r.confirmed, 4);
            } else {
                r.transcript(b"ma", false);
                assert_eq!(&r.words[..7], b"Open ma");
                r.transcript(b"news", true);
                assert_eq!(&r.words[..9], b"Open news");
            }
        }
    }

    #[test]
    fn desktop_caption_keeps_pause_boundary_across_retries_and_caps_requests() {
        let admission = crate::allocation::Alloc::UNLIMITED;
        let (client, _mic) = UnixStream::pair().unwrap();
        let mut r = Recording::begin(&admission, None, move || Some(client)).unwrap();
        let (tx, rx) = std::sync::mpsc::sync_channel(60);
        r.snapshots = rx;
        let now = Instant::now();
        for value in [0, 0, 0, 0, 0, 0, 1] {
            tx.send(vec![value; BLOCK_BYTES]).unwrap();
        }
        assert!(r.latest(&admission, now).is_none());
        for value in [2, 0, 0, 3] {
            tx.send(vec![value; BLOCK_BYTES]).unwrap();
        }
        for _ in 0..2 {
            let clip = r.latest(&admission, now).unwrap();
            assert_eq!(clip.len(), 4 * BLOCK_BYTES);
            assert_eq!(clip[0], 1);
        }
        r.sent();
        assert!(r.latest(&admission, now).is_none());
        r.held = Some(Vec::new());
        r.segments = 7;
        assert_eq!(r.latest(&admission, now).unwrap(), [3; BLOCK_BYTES]);
        r.sent();
        tx.send(vec![4; BLOCK_BYTES]).unwrap();
        assert!(r.latest(&admission, now).is_none());
    }

    #[test]
    fn desktop_caption_timeout_keeps_newest_speech_and_stop_drains_inflight_block() {
        use std::io::Read;
        let admission = crate::allocation::Alloc::UNLIMITED;
        let (client, mut mic) = UnixStream::pair().unwrap();
        mic.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        let mut r = Recording::begin(&admission, None, move || Some(client)).unwrap();
        let mut control = [0];
        mic.read_exact(&mut control).unwrap();
        assert_eq!(control, [3]);
        let now = Instant::now();
        let until = now + Duration::from_secs(10);
        r.caption = Some(Caption {
            id: 1,
            until,
            pcm: None,
        });
        for b in [1, 1, 2, 2, 3] {
            mic.write_all(&[255]).unwrap();
            mic.write_all(&[b; BLOCK_BYTES]).unwrap();
        }
        while r.prefix.len() < 5 * BLOCK_BYTES {
            assert!(r.latest(&admission, now).is_none());
            assert!(now.elapsed() < Duration::from_secs(2));
            thread::sleep(Duration::from_millis(1));
        }
        let latest = r.latest(&admission, until).unwrap();
        assert!(r.caption.is_none());
        assert_eq!(latest.len(), 5 * BLOCK_BYTES);
        assert_eq!(&latest[4 * BLOCK_BYTES..], &[3; BLOCK_BYTES]);
        r.stop();
        mic.read_exact(&mut control).unwrap();
        assert_eq!(control, [1]);
        mic.write_all(&[255]).unwrap();
        mic.write_all(&[4; BLOCK_BYTES]).unwrap();
        mic.write_all(&(6 * BLOCK_BYTES as u32 + 2).to_be_bytes())
            .unwrap();
        mic.write_all(&[5; 2]).unwrap();
        loop {
            if let Some(clip) = r.poll().unwrap() {
                assert_eq!(&clip[..latest.len()], latest.as_slice());
                assert_eq!(&clip[latest.len()..6 * BLOCK_BYTES], &[4; BLOCK_BYTES]);
                assert_eq!(&clip[6 * BLOCK_BYTES..], &[5; 2]);
                break;
            }
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn seat_enforces_the_negotiated_round_ceiling() {
        for limit in [2, 48, 96] {
            let mut task = Task::new();
            task.limit = limit;
            for _ in 1..limit {
                assert!(task.reserve_follow_up());
            }
            assert!(!task.reserve_follow_up());
            assert_eq!(task.steps + 1, limit);
        }
    }

    #[test]
    fn desktop_question_draft_edits_at_capacity_and_needs_room_for_review() {
        let mut p = Prompt::new();
        p.finish(b"error");
        p.review(None);
        assert!(p.card.draft.is_none());
        p.complete(&[b'x'; 512]);
        p.review(None);
        let draft = p.card.draft.as_mut().unwrap();
        assert!(!draft.fits(320, 600));
        assert!(!draft.fits(800, 120));
        assert!(draft.fits(800, 600));
        draft.edit(Key::Type(b'y'));
        assert_eq!(draft.text(), &[b'x'; 512]);
        for _ in 0..513 {
            draft.edit(Key::Left);
        }
        draft.edit(Key::Backspace);
        draft.edit(Key::Delete);
        draft.edit(Key::Type(b'\n'));
        draft.edit(Key::Type(b'y'));
        assert_eq!(&draft.text()[..2], b"yx");
        assert_eq!(draft.text().len(), 512);
        assert_eq!(p.card.answer(), &[b'x'; 512]);
    }

    #[test]
    fn rgb_drops_the_padding_byte_and_reorders_bgrx() {
        let capture = Capture {
            width: 2,
            height: 1,
            pixels: vec![1, 2, 3, 0xff, 4, 5, 6, 0xee],
        };
        assert_eq!(capture.into_rgb().unwrap(), vec![3, 2, 1, 6, 5, 4]);
    }

    #[test]
    fn the_chooser_holds_its_capture_only_while_up() {
        let mut chooser = Chooser::default();
        assert!(!chooser.visible());
        let capture = || Capture {
            width: 1,
            height: 1,
            pixels: vec![0; 4],
        };
        chooser.open(capture(), true);
        assert!(chooser.visible() && chooser.saves());
        assert!(chooser.take().is_some());
        assert!(!chooser.visible());
        assert!(chooser.take().is_none());
        chooser.open(capture(), false);
        chooser.close();
        assert!(!chooser.visible());
    }

    #[test]
    fn only_a_saving_session_offers_save() {
        let without: Vec<&Row> = rows(false).collect();
        let with: Vec<&Row> = rows(true).collect();
        assert_eq!(without, [&COPY, &CANCEL]);
        assert_eq!(with, [&COPY, &SAVE, &CANCEL]);
        assert_eq!(card_height(true), card_height(false) + ROW_STEP);
    }

    #[test]
    fn every_row_fits_and_is_in_the_font() {
        for row in rows(true) {
            assert!(
                KEYS_LEFT + Text::width(row.keys) <= ACTION_LEFT,
                "{}",
                row.keys
            );
            assert!(
                ACTION_LEFT + Text::width(row.action) <= CARD_WIDTH - KEYS_LEFT,
                "{}",
                row.action
            );
            for character in row.keys.chars().chain(row.action.chars()) {
                assert!(crate::text::covered(character), "{character:?}");
            }
        }
        const _: () = assert!(TITLE_TOP + ROW_STEP < FIRST_ROW_TOP);
        // 800x600 holds the card whole.
        assert!(card_height(true) <= 600 - CARD_PADDING * 2);
    }

    #[test]
    fn a_visible_card_paints_inside_itself_and_a_hidden_one_nothing() {
        let (width, height) = (800usize, 600usize);
        let stride = width * 4;
        let mut frame = vec![0u8; stride * height];
        let mut chooser = Chooser::default();
        chooser.paint(&mut frame, width, height, stride, &Text::default());
        assert!(frame.iter().all(|byte| *byte == 0));
        chooser.open(
            Capture {
                width: 1,
                height: 1,
                pixels: vec![0; 4],
            },
            true,
        );
        chooser.paint(&mut frame, width, height, stride, &Text::default());
        let left = (width - CARD_WIDTH) / 2;
        let top = (height - card_height(true)) / 2;
        let mut painted = 0;
        for y in 0..height {
            for x in 0..width {
                let at = y * stride + x * 4;
                if frame[at..at + 4].iter().any(|byte| *byte != 0) {
                    painted += 1;
                    assert!(
                        (left..left + CARD_WIDTH).contains(&x)
                            && (top..top + card_height(true)).contains(&y),
                        "{x},{y} escaped the card"
                    );
                }
            }
        }
        assert!(painted > 0);
    }

    /// The worker itself: a saved file is a PNG of the capture's size
    /// under the stamped name, a copy owns the selection, and each says so
    /// on the bar.
    #[test]
    fn the_worker_encodes_saves_and_copies_and_says_so() {
        let dir = crate::temp_dir::TempDir::new("td-compositor-screenshot-worker").unwrap();
        let framebuffer =
            crate::framebuffer::Framebuffer::test_file(&dir.path().join("fb"), 40, 30, 160)
                .unwrap();
        let mut runtime = Runtime::headless(framebuffer, 7);
        let (writer, _writes) = mpsc::sync_channel(2);
        runtime.clipboard_writer(Some(writer));
        let runtime = Arc::new(Mutex::new(runtime));
        let home = dir.path().join("home");
        std::fs::create_dir(&home).unwrap();
        let jobs = start(Arc::clone(&runtime), Some(home.clone())).unwrap();
        let capture = || Capture {
            width: 3,
            height: 2,
            pixels: (0..24).collect(),
        };
        let wait = |done: &dyn Fn() -> bool| {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            while !done() {
                assert!(std::time::Instant::now() < deadline, "worker stalled");
                thread::sleep(std::time::Duration::from_millis(5));
            }
        };
        jobs.send(Job {
            capture: capture(),
            destination: Destination::Home,
            replaces: None,
        })
        .unwrap();
        wait(&|| runtime.lock().unwrap().has_notice());
        let names: Vec<String> = std::fs::read_dir(&home)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names.len(), 1);
        let name = &names[0];
        assert!(
            name.starts_with("screenshot_") && name.ends_with(".png"),
            "{name}"
        );
        let png = std::fs::read(home.join(name)).unwrap();
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
        // IHDR's width and height.
        assert_eq!(&png[16..24], &[0, 0, 0, 3, 0, 0, 0, 2]);
        assert_eq!(
            runtime.lock().unwrap().take_notice().unwrap(),
            format!("SCREENSHOT SAVED: ~/{name}")
        );

        jobs.send(Job {
            capture: capture(),
            destination: Destination::Clipboard,
            replaces: None,
        })
        .unwrap();
        wait(&|| runtime.lock().unwrap().has_notice());
        let mut runtime = runtime.lock().unwrap();
        assert_eq!(runtime.take_notice().unwrap(), "SCREENSHOT COPIED");
        assert!(runtime.owns_picture());
    }

    #[test]
    fn a_save_never_replaces_a_file_and_is_its_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = crate::temp_dir::TempDir::new("td-compositor-screenshot").unwrap();
        let png = b"\x89PNG not really";
        assert_eq!(
            save(dir.path(), "2026-10-17-142530", png).unwrap(),
            "screenshot_2026-10-17-142530.png"
        );
        assert_eq!(
            save(dir.path(), "2026-10-17-142530", png).unwrap(),
            "screenshot_2026-10-17-142530-1.png"
        );
        let first = dir.path().join("screenshot_2026-10-17-142530.png");
        assert_eq!(std::fs::read(&first).unwrap(), png);
        let mode = std::fs::metadata(&first).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        for suffix in 2..=MAX_SUFFIX {
            save(dir.path(), "2026-10-17-142530", png).unwrap();
            assert!(dir
                .path()
                .join(format!("screenshot_2026-10-17-142530-{suffix}.png"))
                .exists());
        }
        assert!(save(dir.path(), "2026-10-17-142530", png)
            .unwrap_err()
            .contains("taken"));
        // A link where a name would go is never followed: the save takes the
        // next name and the link's target is untouched.
        let target = dir.path().join("target");
        std::fs::write(&target, b"kept").unwrap();
        std::os::unix::fs::symlink(&target, dir.path().join("screenshot_link.png")).unwrap();
        std::os::unix::fs::symlink(
            dir.path().join("absent-target"),
            dir.path().join("screenshot_link-1.png"),
        )
        .unwrap();
        assert_eq!(
            save(dir.path(), "link", png).unwrap(),
            "screenshot_link-2.png"
        );
        assert_eq!(std::fs::read(&target).unwrap(), b"kept");
        assert!(!dir.path().join("absent-target").exists());
        // A folder it cannot write is an error naming the file.
        assert!(save(&dir.path().join("absent"), "x", png)
            .unwrap_err()
            .contains("absent"));
    }
}
