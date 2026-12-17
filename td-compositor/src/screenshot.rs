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
    pub revisions: [u64; 8],
    pub digests: [Option<[u8; 32]>; 8],
    pub samples: [Option<u64>; 8],
    pub workspace: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum App {
    Firefox,
    Mail,
    News,
    Term,
    Installed([u8; 64]),
}

impl App {
    pub fn installed(name: &str) -> Option<Self> {
        if !crate::authority::consent::application_name(name)
            || matches!(name, "mail" | "news" | "term" | "firefox")
        {
            return None;
        }
        let mut bytes = [0; 64];
        bytes
            .get_mut(..name.len())?
            .copy_from_slice(name.as_bytes());
        Some(Self::Installed(bytes))
    }
    pub fn name(&self) -> &str {
        match self {
            Self::Firefox => "firefox",
            Self::Mail => "mail",
            Self::News => "news",
            Self::Term => "term",
            Self::Installed(bytes) => {
                std::str::from_utf8(bytes.split(|b| *b == 0).next().unwrap_or_default())
                    .unwrap_or_default()
            }
        }
    }

    pub fn matches(self, id: &str) -> bool {
        matches!(
            (self, id),
            (Self::Firefox, "firefox" | "org.mozilla.firefox")
                | (Self::Mail, "td-mail")
                | (Self::News, "td-news")
                | (Self::Term, "td-term")
        )
    }
}

#[derive(Clone, Copy)]
pub(crate) struct AppSlot {
    pub app: App,
    pub tile: Option<PromptTile>,
}

pub(crate) struct AppPlan {
    pub slots: [Option<AppSlot>; 3],
    pub workspace: u8,
    pub destination: u8,
    pub until: Instant,
    /// One supervised start at a time, until its window appears.
    pub starting: Option<App>,
}

impl AppPlan {
    fn parse(choices: Choices, answer: &[u8]) -> Option<Self> {
        let mut words = answer.split(|b| *b == b' ');
        let verb = words.next()?;
        let mut slots: [Option<AppSlot>; 3] = [None; 3];
        for (i, word) in words.enumerate() {
            let app = match word {
                b"firefox" => App::Firefox,
                b"mail" => App::Mail,
                b"news" => App::News,
                b"term" => App::Term,
                [b'@', name @ ..] => App::installed(std::str::from_utf8(name).ok()?)?,
                _ => return None,
            };
            if slots.iter().flatten().any(|s| s.app == app) {
                return None;
            }
            let tile = choices
                .tiles
                .into_iter()
                .flatten()
                .find(|t| app.matches(t.app) || t.registry == Some(app));
            *slots.get_mut(i)? = Some(AppSlot { app, tile });
        }
        if !matches!(
            (verb, slots.iter().flatten().count()),
            (b"OPEN", 1) | (b"SPLIT", 2 | 3)
        ) {
            return None;
        }
        Some(Self {
            slots,
            workspace: choices.workspace,
            destination: choices.workspace,
            until: Instant::now() + Duration::from_secs(90),
            starting: None,
        })
    }

    pub fn missing(&self) -> Option<App> {
        self.slots
            .iter()
            .flatten()
            .find(|s| s.tile.is_none())
            .map(|s| s.app)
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
        hash.update(&tile.surface.generation.to_be_bytes());
        hash.update(&tile.surface.key.client.to_be_bytes());
        hash.update(&tile.surface.key.object.to_be_bytes());
        for part in parts {
            hash.update(part);
        }
        let signature = hash.finalize();
        !self.seen.contains(&signature)
            && crate::allocation::push_in(admission, &mut self.seen, signature).is_ok()
    }

    pub fn record(
        &mut self,
        admission: &impl crate::allocation::Reservations,
        command: &str,
        choices: &Choices,
        action: &DesktopAction,
        more: bool,
    ) -> Result<(), &'static [u8]> {
        let mut hash = crate::sha256::Sha256::new();
        hash.update(command.as_bytes());
        hash.update(&[choices.workspace]);
        for (tile, pixels) in choices.tiles.iter().zip(&choices.digests) {
            if let Some(tile) = tile {
                if matches!(action, DesktopAction::Window(target, _) if target != tile) {
                    continue;
                }
                hash.update(&tile.rect.x.to_be_bytes());
                hash.update(&tile.rect.y.to_be_bytes());
                if let Some(digest) = pixels {
                    hash.update(digest);
                }
            }
        }
        let signature = hash.finalize();
        if self.seen.contains(&signature) && !matches!(action, DesktopAction::Window(_, Step::Wait))
        {
            return Err(b"Stopped before repeating a step on an unchanged target.");
        }
        if more {
            if !self.can_continue() {
                return Err(b"Task reached its step limit. Ask again to continue.");
            }
            crate::allocation::push_in(admission, &mut self.seen, signature)
                .map_err(|_| b"Could not keep task progress.".as_slice())?;
            self.feedback = "done";
            if let DesktopAction::Window(target, _) = action {
                self.watch =
                    choices
                        .tiles
                        .iter()
                        .zip(choices.digests)
                        .find_map(|(tile, digest)| {
                            (tile.as_ref() == Some(target)).then_some((*target, digest?))
                        });
                self.redrawn = false;
            }
            self.steps += 1;
        }
        Ok(())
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

/// Edits stay out of the answer and the model's conversation.
pub(crate) struct Draft {
    pub target: Option<PromptTile>,
    bytes: [u8; 512],
    cursor: usize,
}

impl Draft {
    pub fn text(&self) -> &[u8] {
        self.bytes.split(|b| *b == 0).next().unwrap_or_default()
    }

    fn edit(&mut self, action: ScreenshotAction) {
        let n = self.text().len();
        match action {
            ScreenshotAction::Left => self.cursor = self.cursor.saturating_sub(1),
            ScreenshotAction::Right => self.cursor = (self.cursor + 1).min(n),
            ScreenshotAction::Type(byte) if n < self.bytes.len() && (32..127).contains(&byte) => {
                if let Some(tail) = self.bytes.get_mut(self.cursor..=n) {
                    tail.rotate_right(1);
                    if let Some(first) = tail.first_mut() {
                        *first = byte;
                        self.cursor += 1;
                    }
                }
            }
            ScreenshotAction::Backspace if self.cursor > 0 => {
                self.cursor -= 1;
                self.edit(ScreenshotAction::Delete);
            }
            ScreenshotAction::Delete if self.cursor < n => {
                if let Some(tail) = self.bytes.get_mut(self.cursor..n) {
                    tail.rotate_left(1);
                    if let Some(last) = tail.last_mut() {
                        *last = 0;
                    }
                }
            }
            _ => {}
        }
    }

    fn rows(&self, columns: usize) -> usize {
        (self.text().len() + 1).div_ceil(columns)
    }

    pub fn fits(&self, width: usize, height: usize) -> bool {
        // Keep the opposite half of the screen clear for the selected tile.
        columns(width) >= 60 && height / 2 >= 81 + 19 * self.rows(columns(width))
    }
}

fn columns(width: usize) -> usize {
    (width.saturating_sub(16).min(800).saturating_sub(24) / crate::text::CELL_WIDTH).max(1)
}

pub(crate) const BLOCK_BYTES: usize = 6400;
const BLOCKS: usize = crate::desktop_wire::MAX_VOICE / BLOCK_BYTES;

pub(crate) struct Caption {
    pub id: u64,
    pub until: Instant,
    pub pcm: Option<Vec<u8>>,
}

const WAVE_POINTS: usize = 8;
const WAVE_LENGTH: usize = 80;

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
        mut stream: UnixStream,
        commands: Receiver<()>,
        until: Instant,
        mut clip: Vec<u8>,
        blocks: [Vec<u8>; BLOCKS],
        samples: SyncSender<Vec<u8>>,
        levels: SyncSender<[u16; WAVE_POINTS]>,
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
        stream.write_all(&[3]).ok()?;
        let mut received = 0;
        let mut blocks = blocks.into_iter();
        let mut stopping = false;
        stream.set_read_timeout(Some(Duration::from_secs(1))).ok()?;
        loop {
            if !stopping {
                match commands.recv_timeout(Duration::from_millis(10)) {
                    Ok(()) => stopping = true,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return None,
                    Err(mpsc::RecvTimeoutError::Timeout) => {
                        stopping = Instant::now() + Duration::from_millis(500) >= until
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
            let mut block = blocks.next()?;
            stream.read_exact(&mut block).ok()?;
            let end = received + BLOCK_BYTES;
            clip.get_mut(received..end)?.copy_from_slice(&block);
            received = end;
            if !stopping {
                stream.set_nonblocking(true).ok()?;
                let mut peaks = [0; WAVE_POINTS];
                for (value, pcm) in peaks
                    .iter_mut()
                    .zip(block.chunks_exact(BLOCK_BYTES / WAVE_POINTS))
                {
                    *value = peak(pcm);
                }
                let _ = levels.try_send(peaks);
                samples.try_send(block).ok()?;
            }
        }
        let mut header = [0; 4];
        stream.read_exact(header.get_mut(1..)?).ok()?;
        let len = u32::from_be_bytes(header) as usize;
        if !crate::desktop_wire::valid_voice(len) || len.checked_sub(received)? >= BLOCK_BYTES {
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
                Prompt::display(tail, text);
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
    pub hands_free: Option<HandsFree>,
    pub remote: Option<ViewerAnswer>,
    pub forwarded: bool,
    pub speech: Option<Speech>,
    pub speech_failed: bool,
    pub session: Option<[u8; 32]>,
    pub receipt: Option<([u8; 32], UnixStream)>,
    pub spoken: [u8; 512],
    pub local_mic: bool,
    pub recording: Option<Recording>,
    pub viewer: Result<Option<crate::commit::Target>, ()>,
    pub audio: Vec<u8>,
    pub question: [u8; 256],
    pub pending: Option<(u64, Instant, Option<Capture>)>,
    answer: [u8; 512],
    submitted: [u8; 256],
    pub history: [[u8; 768]; 3],
    pub context: String,
    pub paused: bool,
    pub copied: Option<bool>,
    pub success: bool,
    pub draft: Option<Draft>,
    pub choices: Option<Choices>,
    pub task: Option<Task>,
    pub page: Option<(PromptTile, u64)>,
    pub apps: Option<AppPlan>,
    pub handed_off: bool,
}

impl Prompt {
    pub fn new() -> Self {
        Self {
            question: [0; 256],
            recording: None,
            local_mic: false,
            session: None,
            hands_free: None,
            remote: None,
            forwarded: false,
            speech: None,
            speech_failed: false,
            receipt: None,
            spoken: [0; 512],
            viewer: Ok(None),
            audio: Vec::new(),
            pending: None,
            answer: [0; 512],
            submitted: [0; 256],
            history: [[0; 768]; 3],
            context: String::new(),
            paused: false,
            copied: None,
            success: false,
            draft: None,
            choices: None,
            task: None,
            page: None,
            apps: None,
            handed_off: false,
        }
    }

    pub fn resume(&mut self) {
        if self.task.as_ref().is_some_and(|t| t.monitor.is_some()) {
            self.finish(b"Stopped watching terminal.");
        }
        self.paused = false;
        self.handed_off = false;
        self.copied = None;
    }

    pub fn review(&mut self, target: Option<PromptTile>) {
        if self.pending.is_none() && self.success {
            self.hands_free = None;
            self.speech = None;
            self.recording = None;
            self.copied = None;
            self.draft = Some(Draft {
                target,
                bytes: self.answer,
                cursor: self.answer().len(),
            });
        }
    }

    pub fn selected_tile(&self) -> Option<PromptTile> {
        self.page
            .map(|(tile, _)| tile)
            .or_else(|| self.draft.as_ref()?.target)
    }

    pub fn edit(&mut self, action: ScreenshotAction) -> bool {
        if self.pending.is_some() || self.viewer.is_err() {
            return false;
        }
        if self.page.take().is_some() {
            self.preview(&[]);
        }
        self.copied = None;
        if let Some(draft) = &mut self.draft {
            draft.edit(action);
            return false;
        }
        let n = self.question.iter().take_while(|b| **b != 0).count();
        match action {
            ScreenshotAction::Type(byte) if (32..127).contains(&byte) => {
                if let Some(next) = self.question.get_mut(n) {
                    self.submitted.fill(0);
                    *next = byte;
                }
            }
            ScreenshotAction::Backspace => {
                if let Some(last) = n.checked_sub(1).and_then(|i| self.question.get_mut(i)) {
                    *last = 0;
                }
            }
            ScreenshotAction::Submit => return self.question.iter().any(|b| b.is_ascii_graphic()),
            _ => {}
        }
        false
    }

    pub fn answer(&self) -> &[u8] {
        self.answer.split(|b| *b == 0).next().unwrap_or_default()
    }

    pub fn complete(&mut self, answer: &[u8]) {
        let question = self.log_question();
        self.end_turn(answer, true);
        if !self.answer().is_empty() {
            self.success = true;
            self.history.rotate_left(1);
            if let Some(turn) = self.history.last_mut() {
                let (q, a) = turn.split_at_mut(256);
                q.copy_from_slice(&question);
                a.copy_from_slice(&self.answer);
            }
        }
    }

    pub fn performed(&mut self, workspace: u8, answer: &[u8]) {
        if let Some(task) = &mut self.task {
            task.ready = Some((Instant::now(), workspace));
            self.apps = None;
            self.preview(answer);
        } else {
            self.finish(answer);
        }
    }

    fn log_question(&self) -> [u8; 256] {
        if self.audio.is_empty() {
            return self.question;
        }
        if let Some((words, rest)) = self.spoken.split_first_chunk::<256>() {
            if self.spoken.first() != Some(&0) && rest.iter().all(|b| *b == 0) {
                return *words;
            }
        }
        let mut marker = [0; 256];
        let _ = marker.as_mut_slice().write_all(b"[Voice request]");
        marker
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
        self.preview(answer);
        if let Some((proposed, mut stream)) =
            self.receipt.take().filter(|_| !self.answer().is_empty())
        {
            let session = self.session.unwrap_or(proposed);
            let flags = u8::from(self.session.is_none()) | (u8::from(success) << 1);
            let mut record = [0; 1 + 32 + 512 + 512];
            let mut label = self.spoken;
            if label.first() == Some(&0) {
                let _ = label.as_mut_slice().write_all(&self.log_question());
            }
            let mut fields = record.as_mut_slice();
            if fields
                .write_all(&[flags])
                .and_then(|()| fields.write_all(&session))
                .and_then(|()| fields.write_all(&label))
                .and_then(|()| fields.write_all(&self.answer))
                .is_ok()
                && stream.write_all(&record).is_ok()
            {
                self.session = Some(session);
            }
        }
        self.spoken.fill(0);
        self.submitted = if answer.first().is_none_or(|&b| b == 0) || !self.audio.is_empty() {
            [0; 256]
        } else {
            self.question
        };
        self.speech = None;
        self.remote = None;
        self.recording = None;
        self.audio = Vec::new();
        self.task = None;
        self.draft = None;
        self.choices = None;
        self.page = None;
        self.apps = None;
        self.handed_off = false;
        self.copied = None;
        self.success = false;
        self.pending = None;
        self.context = String::new();
        self.question.fill(0);
    }

    fn idle_heading(&self) -> &'static str {
        if matches!(self.viewer, Ok(Some(_))) {
            "TD-AGENT   Remote desktop"
        } else if self.question == [0; 256] && !self.answer().is_empty() && self.page.is_none() {
            if self.success {
                "TD-AGENT   Answer"
            } else {
                "TD-AGENT   Status"
            }
        } else {
            "TD-AGENT"
        }
    }

    fn shown_question(&self) -> &[u8] {
        let q = if self.question == [0; 256] && !self.answer().is_empty() {
            &self.submitted
        } else {
            &self.question
        };
        q.split(|b| *b == 0).next().unwrap_or_default()
    }

    pub fn preview(&mut self, answer: &[u8]) {
        Self::display(&mut self.answer, answer);
    }

    pub fn display(bytes: &mut [u8], answer: &[u8]) {
        bytes.fill(0);
        for (out, b) in bytes.iter_mut().zip(answer.iter().take_while(|b| **b != 0)) {
            *out = if b.is_ascii_graphic() { *b } else { b' ' };
        }
    }

    pub fn paint(&self, frame: &mut [u8], width: usize, height: usize, stride: usize, text: &Text) {
        if self.paused {
            let label = if self.task.as_ref().is_some_and(|t| t.monitor.is_some()) {
                "TD-AGENT   Watching terminal   Resume to stop"
            } else if self.task.as_ref().is_some_and(|t| t.summarizing) {
                "TD-AGENT   Summarizing terminal"
            } else if self.handed_off {
                "TD-AGENT   Draft copied   Check terminal before pasting"
            } else if self.success {
                "TD-AGENT   Answer ready"
            } else if !self.answer().is_empty() {
                "TD-AGENT   Status available"
            } else {
                "TD-AGENT   Paused"
            };
            let w = (Text::width(label) + 24).min(width);
            let x = width.saturating_sub(w + 10);
            let y = height.saturating_sub(40);
            let card = (x, y, w, 30);
            ui::fill(frame, width, height, stride, card, CARD);
            ui::border(frame, width, height, stride, card, [0x70, 0xc0, 0xf0, 0]);
            text.draw(
                frame,
                width,
                height,
                stride,
                (x + 12, y + 7),
                label,
                ([0xb0, 0xd8, 0xf0, 0], CARD),
                card,
            );
            return;
        }
        let w = width.saturating_sub(16).min(800);
        let columns = columns(width);
        let trim = |bytes: &[u8]| bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
        let question = self.shown_question();
        let answer = self.answer.get(..trim(&self.answer)).unwrap_or_default();
        let words = self
            .recording
            .as_ref()
            .and_then(|r| r.words.get(..trim(&r.words)))
            .unwrap_or_default();
        let rows = self.draft.as_ref().map_or_else(
            || {
                if self.recording.is_some() {
                    4 + words.len().div_ceil(columns) + answer.len().div_ceil(columns)
                } else {
                    question.len().div_ceil(columns).max(1) + answer.len().div_ceil(columns)
                }
            },
            |draft| draft.rows(columns),
        );
        let h = (65 + rows * 19).min(height.saturating_sub(16));
        let x = width.saturating_sub(w) / 2;
        let changed = self
            .page
            .and_then(|(tile, baseline)| Some(tile.sample(frame, stride)? != baseline));
        let target = self
            .draft
            .as_ref()
            .filter(|d| d.fits(width, height))
            .and_then(|d| d.target)
            .or_else(|| self.page.map(|(tile, _)| tile));
        let mut y = height.saturating_sub(h + 12);
        if let Some(target) = target {
            let r = target.rect;
            for i in 0..3 {
                ui::border(
                    frame,
                    width,
                    height,
                    stride,
                    (
                        r.x + i,
                        r.y + i,
                        r.width.saturating_sub(2 * i),
                        r.height.saturating_sub(2 * i),
                    ),
                    [0x50, 0xe0, 0xff, 0],
                );
            }
            if r.y + r.height / 2 > height / 2 {
                y = 8;
            }
        }
        let card = (x, y, w, h);
        ui::fill(frame, width, height, stride, card, CARD);
        let accent = [0xb0, 0xd8, 0xf0, 0];
        ui::border(frame, width, height, stride, card, accent);
        let mut line = |row, label: &str, ink| {
            text.draw(
                frame,
                width,
                height,
                stride,
                (
                    if row == 0 {
                        x + w.saturating_sub(Text::width(label)) / 2
                    } else {
                        x + 12
                    },
                    y + 10 + row * 19,
                ),
                label,
                (ink, CARD),
                card,
            )
        };
        if self.viewer.is_err() {
            line(0, "TD-AGENT   Viewer unavailable", accent);
            line(1, "Update both desktops to use Super+A.", accent);
            line(2, "Press Esc, then F7 to type a remote prompt.", accent);
            return;
        }
        if let Some(recording) = &self.recording {
            line(
                0,
                if self.hands_free.is_some() && recording.viewer.is_some() {
                    "Remote desktop   Hands-free   Ctrl+H off"
                } else if self.hands_free.is_some() {
                    "TD-AGENT   Hands-free   Ctrl+H off"
                } else if recording.viewer.is_some() {
                    "TD-AGENT   Remote desktop"
                } else {
                    "TD-AGENT"
                },
                accent,
            );
            line(
                1,
                if recording.transcribing {
                    "MIC OFF   Transcribing full recording..."
                } else if recording.submitting && recording.held.is_some() {
                    "MIC OFF   Preparing request..."
                } else if recording.submitting {
                    "Stopping microphone..."
                } else if recording.held.is_some() {
                    "MIC OFF   Recording ready"
                } else if !recording.received {
                    "MIC ON   Waiting for sound..."
                } else if recording.wave.iter().any(|p| *p >= 32000) {
                    "MIC ON   Clipping   Lower input volume"
                } else if recording.wave.iter().all(|p| *p < 64) {
                    "MIC ON   Very quiet   Check microphone"
                } else {
                    "MIC ON   Listening   Up to 11.5s"
                },
                accent,
            );
            if !recording.submitting {
                line(
                    3,
                    if recording.as_text {
                        "Speech to text   Enter sends text   Ctrl+M switch"
                    } else {
                        "Direct audio   Enter sends audio   Ctrl+M switch"
                    },
                    [255, 255, 255, 0],
                );
            }
            line(
                4,
                if recording.submitting {
                    "Esc discard"
                } else if recording.failed {
                    "Captions unavailable   Type for text   Esc discard"
                } else if self.hands_free.is_some() && self.speech_failed {
                    "Voice playback unavailable   Ctrl+H off"
                } else if self.hands_free.is_some() {
                    "Pause to send   Speak to interrupt   Esc end"
                } else {
                    "Provider captions   Ctrl+H hands-free   Esc end"
                },
                accent,
            );
            for (row, chunk) in words.chunks(columns).enumerate() {
                line(
                    row + 5,
                    std::str::from_utf8(chunk).unwrap_or_default(),
                    accent,
                );
            }
            for (row, chunk) in answer.chunks(columns).enumerate() {
                line(
                    row + 5 + words.len().div_ceil(columns),
                    std::str::from_utf8(chunk).unwrap_or_default(),
                    [255, 255, 255, 0],
                );
            }
            let span = w.saturating_sub(24);
            let middle = y + 10 + 2 * 19 + 8;
            if middle + 8 < y + h && span >= WAVE_LENGTH {
                for (i, &level) in recording.wave.iter().enumerate() {
                    let half =
                        level.saturating_div(64).checked_ilog2().unwrap_or(0).min(7) as usize;
                    let color = if level >= 32000 {
                        [100, 140, 255, 0]
                    } else if level < 64 {
                        [120, 104, 90, 0]
                    } else {
                        [194, 214, 96, 0]
                    };
                    ui::fill(
                        frame,
                        width,
                        height,
                        stride,
                        (
                            x + 12 + i * span / WAVE_LENGTH,
                            middle - half,
                            (span / WAVE_LENGTH).saturating_sub(2).max(1),
                            half * 2 + 1,
                        ),
                        color,
                    );
                }
            }
            return;
        }
        if let Some(draft) = &self.draft {
            let heading = if !draft.fits(width, height) {
                "Enlarge window to review"
            } else if target.is_none() {
                "No terminal selected   Show td-term and press Tab"
            } else if self.copied == Some(false) {
                "Copy unavailable   Check draft and selected window"
            } else {
                "TERMINAL DRAFT   Check outlined window   Type to edit"
            };
            line(0, heading, accent);
            for (i, part) in draft.text().chunks(columns).enumerate() {
                line(
                    i + 1,
                    std::str::from_utf8(part).unwrap_or_default(),
                    [255, 255, 255, 0],
                );
            }
            line(
                rows + 1,
                "Tab next   Ctrl+C copy + focus   Ctrl+T back   Esc end",
                accent,
            );
            if draft.fits(width, height) {
                ui::fill(
                    frame,
                    width,
                    height,
                    stride,
                    (
                        x + 12 + draft.cursor % columns * crate::text::CELL_WIDTH,
                        y + 29 + draft.cursor / columns * 19,
                        2,
                        16,
                    ),
                    accent,
                );
            }
            return;
        }
        let mut progress = [0u8; 64];
        if let Some(task) = &self.task {
            let _ = progress.as_mut_slice().write_fmt(format_args!(
                "TD-AGENT   Step {} of {}   {}",
                task.steps + 1,
                task.limit,
                if self
                    .pending
                    .as_ref()
                    .is_some_and(|(_, _, capture)| capture.is_some())
                {
                    "Waiting for td-agent..."
                } else if task.ready.is_some() {
                    "Waiting for the desktop..."
                } else if task.observed {
                    "Sharing requested screen"
                } else {
                    "Working..."
                }
            ));
        }
        line(
            0usize,
            if self.apps.is_some() {
                "TD-AGENT   Opening windows..."
            } else if self.task.is_some() {
                std::str::from_utf8(&progress)
                    .unwrap_or_default()
                    .trim_end_matches('\0')
            } else {
                self.idle_heading()
            },
            accent,
        );
        line(
            rows + 1,
            match self.copied {
                Some(true) => "Answer copied   Ctrl+T review   Tab pause   Esc end",
                Some(false) => "Copy unavailable   Tab pause   Esc end",
                None if self.choices.is_some() || self.apps.is_some() || self.task.is_some() => {
                    "Backspace cancel   Tab cancel and pause   Esc end"
                }
                None if changed == Some(true) => "Window pixels changed   Tab pause   Esc end",
                None if changed == Some(false) => "No visual change detected   Tab pause   Esc end",
                None if self.question != [0; 256] => "Enter send   Tab pause   Esc end",
                None if self.page.is_some() => "Tab pause   Esc end",
                None if self.local_mic && self.success => {
                    "Enter voice   Ctrl+T review   Ctrl+C copy   Esc end"
                }
                None if self.local_mic => "Enter voice   Tab pause   Esc end",
                None if self.success => "Ctrl+T review   Ctrl+C copy   Tab pause   Esc end",
                None => "Tab pause   Esc end",
            },
            [0x98, 0xa8, 0xb8, 0],
        );
        if question.is_empty() {
            line(
                1,
                if answer.is_empty() {
                    "Ask a question or give a task..."
                } else if self.success {
                    "Previous answer"
                } else {
                    "Desktop prompt"
                },
                [0x98, 0xa8, 0xb8, 0],
            );
        }
        for (i, part) in question.chunks(columns).enumerate() {
            line(
                i + 1,
                std::str::from_utf8(part).unwrap_or_default(),
                [255, 255, 255, 0],
            );
        }
        for (i, part) in answer.chunks(columns).enumerate() {
            line(
                i + 1 + question.len().div_ceil(columns).max(1),
                std::str::from_utf8(part).unwrap_or_default(),
                accent,
            );
        }
    }
}

/// The card, and the capture it holds while it is up: closing it for any
/// reason, a lock or secure attention among them, drops the pixels.
#[derive(Default)]
pub(crate) struct Chooser {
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
    }

    pub fn visible(&self) -> bool {
        self.capture.is_some() || self.prompt.as_ref().is_some_and(|p| !p.paused)
    }

    pub fn saves(&self) -> bool {
        self.saves
    }

    pub fn paint(&self, frame: &mut [u8], width: usize, height: usize, stride: usize, text: &Text) {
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
        [9] => {}
        [17] | [13] => {
            let mut session = [0; 32];
            let mut receive = |mut rest: &mut [u8]| -> Result<(), String> {
                while !rest.is_empty() {
                    if Instant::now() >= deadline {
                        return Err(String::new());
                    }
                    let n = match stream.read(rest) {
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        other => other.map_err(|_| String::new())?,
                    };
                    if n == 0 {
                        return Err(String::new());
                    }
                    rest = rest.get_mut(n..).ok_or_else(String::new)?;
                }
                Ok(())
            };
            receive(&mut session)?;
            if !session
                .iter()
                .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            {
                return Ok(());
            }
            if request == [17] {
                let mut limits = [0; 3];
                receive(&mut limits)?;
                stream.set_nonblocking(true).map_err(|_| String::new())?;
                runtime
                    .lock()
                    .map_err(|_| String::new())?
                    .watch_desktop(session, stream, limits);
                return Ok(());
            }
            let mut question = [0; 256];
            let mut turns = [[0; 768]; 3];
            receive(&mut question)?;
            receive(turns.as_flattened_mut())?;
            let accepted = runtime
                .lock()
                .map_err(|_| String::new())?
                .resume_desktop(session, question, turns)?;
            return crate::control::write_answer(&mut stream, &[u8::from(accepted)], deadline);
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
        [3] | [4] | [6] | [7] | [11] | [14] => {
            let mut id = [0; 8];
            stream.read_exact(&mut id).map_err(|_| String::new())?;
            if matches!(request, [4] | [14]) {
                let mut rt = runtime.lock().map_err(|_| String::new())?;
                let live = if request == [14] {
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
    let (id, question, capture, history, context, audio) = {
        let mut rt = runtime.lock().map_err(|_| String::new())?;
        let Some((id, question, capture, history, context)) = rt.take_agent_capture() else {
            return Ok(());
        };
        (id, question, capture, history, context, rt.agent_audio()?)
    };
    crate::control::write_answer(&mut stream, &id.to_be_bytes(), deadline)?;
    crate::control::write_answer(&mut stream, &question, deadline)?;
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
        assert!(p.idle_heading().contains("Status"));
        p.viewer = Ok(Some(crate::commit::Target {
            key: crate::scene::SurfaceKey {
                client: 1,
                object: 10,
            },
            generation: 1,
        }));
        assert!(p.idle_heading().contains("Remote desktop"));
        p.edit(ScreenshotAction::Type(b'h'));
        assert!(p.idle_heading().contains("Remote desktop"));
    }

    #[test]
    fn desktop_prompt_keeps_the_question_beside_its_answer_or_failure() {
        for ok in [true, false] {
            let mut p = Prompt::new();
            for b in b"hello" {
                p.edit(ScreenshotAction::Type(*b));
            }
            assert!(p.edit(ScreenshotAction::Submit));
            if ok {
                p.complete(b"Hello!");
            } else {
                p.finish(b"Could not start td-agent");
            }
            assert_eq!(p.shown_question(), b"hello");
            assert!(!p.answer().is_empty());
            assert!(!p.edit(ScreenshotAction::Submit));
            p.edit(ScreenshotAction::Type(b'x'));
            assert_eq!(p.shown_question(), b"x");
            p.edit(ScreenshotAction::Backspace);
            assert!(p.shown_question().is_empty());
            p.question[0] = b'x';
            p.audio = vec![1; 3200];
            p.complete(b"answer");
            assert!(p.shown_question().is_empty());
            p.question[0] = b'y';
            p.finish(&[0; 512]);
            assert_eq!(p.submitted, [0; 256]);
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
    fn task_reserves_the_last_round_for_finishing() {
        let mut task = Task::new();
        let choices = Choices {
            tiles: [None; 8],
            revisions: [0; 8],
            samples: [None; 8],
            digests: [None; 8],
            workspace: 1,
        };
        let admission = crate::allocation::Alloc::UNLIMITED;
        let action = DesktopAction::parse(choices, b"OPEN news").unwrap();
        for round in 1..task.limit {
            task.record(
                &admission,
                &format!("command {round:0100}"),
                &choices,
                &action,
                true,
            )
            .unwrap();
        }
        assert!(task
            .record(&admission, "OPEN news", &choices, &action, true)
            .is_err());
        assert!(task
            .record(&admission, "OPEN news", &choices, &action, false)
            .is_ok());
    }

    #[test]
    fn desktop_question_draft_edits_at_capacity_and_needs_room_for_review() {
        let mut p = Prompt::new();
        p.finish(b"error");
        p.review(None);
        assert!(p.draft.is_none());
        p.complete(&[b'x'; 512]);
        p.review(None);
        let draft = p.draft.as_mut().unwrap();
        assert!(!draft.fits(320, 600));
        assert!(!draft.fits(800, 120));
        assert!(draft.fits(800, 600));
        draft.edit(ScreenshotAction::Type(b'y'));
        assert_eq!(draft.text(), &[b'x'; 512]);
        for _ in 0..513 {
            draft.edit(ScreenshotAction::Left);
        }
        draft.edit(ScreenshotAction::Backspace);
        draft.edit(ScreenshotAction::Delete);
        draft.edit(ScreenshotAction::Type(b'\n'));
        draft.edit(ScreenshotAction::Type(b'y'));
        assert_eq!(&draft.text()[..2], b"yx");
        assert_eq!(draft.text().len(), 512);
        assert_eq!(p.answer(), &[b'x'; 512]);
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
