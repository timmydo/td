#![forbid(unsafe_code)]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]

//! The widget window against a scripted peer: the toplevel it names, the
//! surface it lays out on configure and keeps through a refused extent,
//! the chords, button phases, wheel travel, focus and close it hands the
//! handler, the poll and wait it runs each turn, the frame it presents
//! from the handler's paint, the clipboard it copies to and pastes from
//! for the handler, and the whole loop over a socket.

#[path = "../../td-font/tests/fonts/mod.rs"]
mod fonts;

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::time::Duration;
use td_ui::client::{App, DISPLAY, REGISTRY, SHM, SURFACE, SYNC, TOPLEVEL, XDG_SURFACE};
use td_ui::clipboard::{MAX_BYTES, MAX_IMAGE_BYTES};
use td_ui::data::{PLAIN, PNG, UTF8};
use td_ui::keyboard::Held;
use td_ui::keys::{self, Section};
use td_ui::prose::Faces;
use td_ui::raster::{
    GlyphStyle, Primitive, Raster, Rect, Scale, Surface, TextFamily, PAPER, SELECTED,
};
use td_ui::theme::{HARBOR, MOSS, SAND};
use td_ui::typeface::Typeface;
use td_ui::wayland::{backing_file, peer, Connection, IDLE_WAIT};
use td_ui::window::{
    run, Clipboard, Flow, Handler, Input, PointerPhase, Refusal, Window, DEFAULT_HEIGHT,
    DEFAULT_WIDTH,
};
use td_ui::wire::{self, Builder, Cursor, Message};

const BLUE: u32 = 0x0033aa;

/// An input as the recorder keeps it: the chord owned.
#[derive(Clone, Debug, Eq, PartialEq)]
enum Record {
    Key(String, bool),
    /// Phase, position, `extend`, `follow`.
    Pointer(PointerPhase, i64, i64, bool, bool),
    Context(i64, i64),
    /// A middle press, which the recorder takes only when asked to.
    Middle(i64, i64),
    CancelPointer,
    Hover(Option<(i64, i64)>),
    Wheel(isize, isize),
    Resize(usize, usize),
    Focus(bool),
    Close,
    Paste(String),
    PasteImage(String, Vec<u8>),
}

impl Record {
    fn of(input: Input<'_>) -> Self {
        match input {
            Input::Key { chord, repeat } => Self::Key(chord.to_string(), repeat),
            Input::Pointer {
                phase,
                x,
                y,
                extend,
                follow,
            } => Self::Pointer(phase, x, y, extend, follow),
            Input::Context { x, y } => Self::Context(x, y),
            Input::CancelPointer => Self::CancelPointer,
            Input::Hover(at) => Self::Hover(at),
            Input::Wheel { rows, columns } => Self::Wheel(rows, columns),
            Input::Resize(surface) => Self::Resize(surface.width, surface.height),
            Input::Focus(focused) => Self::Focus(focused),
            Input::Close => Self::Close,
            Input::Paste(text) => Self::Paste(text.to_string()),
            Input::PasteImage { mime, bytes } => Self::PasteImage(mime.to_string(), bytes.to_vec()),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum NativeKey {
    Press(u32, String, bool, Held),
    Release(u32, Held),
    Cancel,
}

/// A handler that records what the window hands it and answers as told.
struct Recorder {
    physical: Vec<NativeKey>,
    inputs: Vec<Record>,
    hovers: Vec<Option<(i64, i64)>>,
    motions: Vec<Option<(i64, i64)>>,
    polls: Vec<u64>,
    notices: Vec<String>,
    quit_on: Option<Record>,
    quit_at_poll: Option<u64>,
    wait: u64,
    redraw: bool,
    redraw_queries: std::cell::Cell<usize>,
    paints: Vec<Surface>,
    submitted: usize,
    title: String,
    /// A chord (or `press` and `release`, the left button's) on which
    /// the recorder copies the text, and one on which it pastes; what
    /// the clipboard answered each time, and what it said of itself at
    /// each input.
    copy_on: Option<(String, Arc<str>)>,
    owned_copy: Option<td_ui::clipboard::OwnedText>,
    paste_on: Option<String>,
    image_on: Option<String>,
    outcomes: Vec<Result<(), Refusal>>,
    states: Vec<(bool, bool, bool)>,
    /// `has_image` at each picture paste asked.
    images: Vec<bool>,
    /// Asks the window to withdraw what it copied, answered once.
    withdraw: bool,
    /// Asks the window to clear its frames, answered once.
    scrub: bool,
    /// The keys the recorder says it binds, and the chord on which it
    /// asks the window for its key list.
    keys: Vec<Section>,
    help_on: Option<String>,
    show_keys: bool,
    /// Paints a prose glyph beside the corner's.
    prose: bool,
    marker: bool,
    /// Takes the middle button's presses, as `Record::Middle`.
    middle: bool,
}

impl Recorder {
    fn new() -> Self {
        Self {
            physical: Vec::new(),
            inputs: Vec::new(),
            hovers: Vec::new(),
            motions: Vec::new(),
            polls: Vec::new(),
            notices: Vec::new(),
            quit_on: None,
            quit_at_poll: None,
            wait: 5000,
            redraw: false,
            redraw_queries: std::cell::Cell::new(0),
            paints: Vec::new(),
            submitted: 0,
            title: "Recorder".into(),
            copy_on: None,
            owned_copy: None,
            paste_on: None,
            image_on: None,
            outcomes: Vec::new(),
            states: Vec::new(),
            images: Vec::new(),
            withdraw: false,
            scrub: false,
            keys: Vec::new(),
            help_on: None,
            show_keys: false,
            prose: false,
            marker: false,
            middle: false,
        }
    }
    fn paints(&self) -> usize {
        self.paints.len()
    }
}

/// One blue fill at the surface's corner over paper.
struct Corner(Surface);

impl td_ui::raster::Composition for Corner {
    fn surface(&self) -> Surface {
        self.0
    }
    fn emit(&self, _: Rect, sink: &mut dyn FnMut(td_ui::raster::Draw)) {
        for (rect, color) in [
            (self.0.bounds(), PAPER),
            (
                Rect {
                    x: 0,
                    y: 0,
                    width: 8,
                    height: 16,
                },
                BLUE,
            ),
        ] {
            sink(td_ui::raster::Draw {
                clip: rect,
                primitive: Primitive::Fill { rect, color },
            });
        }
        // A glyph on the grid, which a typeface's face executes.
        sink(td_ui::raster::Draw {
            clip: self.0.bounds(),
            primitive: Primitive::Glyph {
                x: 40,
                y: 16,
                scalar: '0',
                style: GlyphStyle::regular(BLUE, PAPER),
            },
        });
    }
}

/// A Sans 'm' right of the corner's glyph.
fn prose_glyph(surface: Surface) -> td_ui::raster::Draw {
    td_ui::raster::Draw {
        clip: surface.bounds(),
        primitive: Primitive::Glyph {
            x: 56,
            y: 10,
            scalar: 'm',
            style: GlyphStyle::regular(BLUE, PAPER).with_family(TextFamily::Sans),
        },
    }
}

impl Handler for Recorder {
    fn physical_key(
        &mut self,
        evdev: u32,
        chord: &str,
        repeat: bool,
        held: Held,
        board: &mut dyn Clipboard,
    ) -> Flow {
        self.physical
            .push(NativeKey::Press(evdev, chord.into(), repeat, held));
        self.input(Input::Key { chord, repeat }, board)
    }
    fn key_released(&mut self, evdev: u32, held: Held) {
        self.physical.push(NativeKey::Release(evdev, held));
    }
    fn cancel_keys(&mut self) {
        self.physical.push(NativeKey::Cancel);
    }

    fn title(&self) -> &str {
        &self.title
    }
    fn middle(&mut self, x: i64, y: i64) -> Flow {
        if !self.middle {
            return Flow::Continue;
        }
        let record = Record::Middle(x, y);
        let quit = self.quit_on.as_ref() == Some(&record);
        self.inputs.push(record);
        if quit {
            Flow::Quit
        } else {
            Flow::Continue
        }
    }
    fn motion(&mut self, at: Option<(i64, i64)>) {
        self.motions.push(at);
    }
    fn app_id(&self) -> &str {
        "td-recorder"
    }
    fn input(&mut self, input: Input<'_>, clipboard: &mut dyn Clipboard) -> Flow {
        let record = Record::of(input);
        if let Record::Hover(at) = record {
            self.hovers.push(at);
            return Flow::Continue;
        }
        self.states.push((
            clipboard.available(),
            clipboard.has_text(),
            clipboard.pasting(),
        ));
        let name = match input {
            Input::Key { chord, .. } => Some(chord.to_string()),
            Input::Pointer {
                phase: PointerPhase::Press,
                ..
            } => Some("press".to_string()),
            Input::Pointer {
                phase: PointerPhase::Release,
                ..
            } => Some("release".to_string()),
            Input::CancelPointer => Some("cancel".to_string()),
            _ => None,
        };
        if let Some(name) = name {
            if let Some(text) = self.owned_copy.take() {
                self.outcomes.push(clipboard.copy_owned(text));
            }
            if let Some((chord, text)) = &self.copy_on {
                if *chord == name {
                    self.outcomes.push(clipboard.copy(text.clone()));
                }
            }
            if self.paste_on.as_deref() == Some(name.as_str()) {
                self.outcomes.push(clipboard.paste());
            }
            if self.image_on.as_deref() == Some(name.as_str()) {
                self.images.push(clipboard.has_image());
                self.outcomes.push(clipboard.paste_image());
            }
            if self.help_on.as_deref() == Some(name.as_str()) {
                self.show_keys = true;
            }
        }
        let quit = self.quit_on.as_ref() == Some(&record);
        self.inputs.push(record);
        if quit {
            Flow::Quit
        } else {
            Flow::Continue
        }
    }
    fn poll(&mut self, now: u64) -> Flow {
        self.polls.push(now);
        if self.quit_at_poll.is_some_and(|at| now >= at) {
            Flow::Quit
        } else {
            Flow::Continue
        }
    }
    fn wait_ms(&self, _: u64) -> u64 {
        self.wait
    }
    fn needs_redraw(&self) -> bool {
        self.redraw_queries.set(self.redraw_queries.get() + 1);
        self.redraw
    }
    fn paint(&mut self, raster: &mut Raster<'_, '_>, surface: Surface) -> Result<(), String> {
        self.paints.push(surface);
        self.redraw = false;
        raster
            .paint(&Corner(surface), surface.bounds())
            .map_err(|why| why.to_string())?;
        if self.prose {
            raster.draw(prose_glyph(surface));
        }
        if self.marker {
            let rect = Rect {
                x: 4,
                y: 22,
                width: 2,
                height: 1,
            };
            raster.draw(td_ui::raster::Draw {
                clip: rect,
                primitive: Primitive::Fill { rect, color: BLUE },
            });
        }
        Ok(())
    }
    fn notice(&mut self, message: &str) {
        self.notices.push(message.to_string());
    }
    fn frame_submitted(&mut self, _: Surface) {
        self.submitted += 1;
    }

    fn take_withdrawal(&mut self) -> bool {
        std::mem::take(&mut self.withdraw)
    }
    fn take_scrub(&mut self) -> bool {
        std::mem::take(&mut self.scrub)
    }
    fn keys(&self) -> Vec<Section> {
        self.keys.clone()
    }
    fn take_show_keys(&mut self) -> bool {
        std::mem::take(&mut self.show_keys)
    }
}

fn message(object: u32, opcode: u16, words: &[u32]) -> Message {
    let mut b = Builder::new();
    for w in words {
        b.u32(*w);
    }
    wire::take(&mut b.message(object, opcode).unwrap())
        .unwrap()
        .unwrap()
}

fn global(id: u32, name: &str, version: u32) -> Message {
    let mut b = Builder::new();
    b.u32(id);
    b.string(name).unwrap();
    b.u32(version);
    wire::take(&mut b.message(REGISTRY, 0).unwrap())
        .unwrap()
        .unwrap()
}

fn text_request(object: u32, opcode: u16, text: &str) -> Message {
    let mut body = Builder::new();
    body.string(text).unwrap();
    wire::take(&mut body.message(object, opcode).unwrap())
        .unwrap()
        .unwrap()
}

fn pair() -> (UnixStream, UnixStream) {
    let (a, b) = UnixStream::pair().unwrap();
    b.set_read_timeout(Some(Duration::from_millis(10))).unwrap();
    (a, b)
}

fn drain(peer: &UnixStream) -> (Vec<Message>, Vec<File>) {
    peer::drain(peer).unwrap()
}

/// A bound window whose compositor advertises XRGB and one seat with a
/// keyboard and a pointer: `(window, peer, keyboard, pointer)`, the
/// requests so far drained.
fn fixture(handler: &mut Recorder) -> (Window<'_, Recorder>, UnixStream, u32, u32) {
    let (a, b) = pair();
    let mut w = Window::new(handler, a, std::env::temp_dir()).unwrap();
    for event in [
        global(1, "wl_compositor", 4),
        global(2, "wl_shm", 1),
        global(3, "xdg_wm_base", 1),
        global(4, "wl_seat", 7),
    ] {
        w.event(event).unwrap();
    }
    w.event(message(SYNC, 0, &[0])).unwrap();
    w.event(message(DISPLAY, 1, &[SYNC])).unwrap();
    w.event(message(SHM, 0, &[1])).unwrap();
    let seat = w.client().seat().unwrap();
    w.event(message(seat, 0, &[3])).unwrap();
    let keyboard = w.client().keyboard().unwrap();
    let pointer = w.client().pointer().unwrap();
    drain(&b);
    (w, b, keyboard, pointer)
}

/// A bound window whose compositor also advertises a v3 data-device
/// manager: `(window, peer, keyboard, pointer, device)`, the manager's
/// bind and the device request checked and drained.
fn clipboard_fixture(handler: &mut Recorder) -> (Window<'_, Recorder>, UnixStream, u32, u32, u32) {
    let (a, b) = pair();
    let mut w = Window::new(handler, a, std::env::temp_dir()).unwrap();
    for event in [
        global(1, "wl_compositor", 4),
        global(2, "wl_shm", 1),
        global(3, "xdg_wm_base", 1),
        global(4, "wl_seat", 7),
        global(5, "wl_data_device_manager", 3),
    ] {
        w.event(event).unwrap();
    }
    w.event(message(SYNC, 0, &[0])).unwrap();
    w.event(message(DISPLAY, 1, &[SYNC])).unwrap();
    w.event(message(SHM, 0, &[1])).unwrap();
    let seat = w.client().seat().unwrap();
    w.event(message(seat, 0, &[3])).unwrap();
    let keyboard = w.client().keyboard().unwrap();
    let pointer = w.client().pointer().unwrap();
    assert!(w.client().clipboard());
    let (requests, _) = drain(&b);
    // The manager's bind names the new id last; the device request on
    // that id names the device first.
    let manager = requests
        .iter()
        .filter(|m| m.object == REGISTRY && m.opcode == 0)
        .find_map(|m| {
            let mut c = Cursor::new(&m.payload);
            c.u32().unwrap();
            let interface = c.string().unwrap();
            c.u32().unwrap();
            let id = c.u32().unwrap();
            (interface == "wl_data_device_manager").then_some(id)
        })
        .unwrap();
    let device = requests
        .iter()
        .find(|m| m.object == manager && m.opcode == 1)
        .map(|m| Cursor::new(&m.payload).u32().unwrap())
        .unwrap();
    (w, b, keyboard, pointer, device)
}

/// A server offer announcing `mimes`, then selected.
fn selection_offer(w: &mut Window<'_, Recorder>, device: u32, id: u32, mimes: &[&str]) {
    w.event(message(device, 0, &[id])).unwrap();
    for mime in mimes {
        w.event(text_request(id, 0, mime)).unwrap();
    }
    w.event(message(device, 5, &[id])).unwrap();
}

/// `wl_data_source.send` for `mime` carrying `file`, across the socket.
fn send_right(
    w: &mut Window<'_, Recorder>,
    peer: &UnixStream,
    source: u32,
    mime: &str,
    file: &File,
) {
    let mut sender = Connection::new(peer.try_clone().unwrap()).unwrap();
    let mut body = Builder::new();
    body.string(mime).unwrap();
    sender.send(source, 1, body, Some(file)).unwrap();
    w.client().connection().read_more().unwrap();
    while let Some(event) = w.client().connection().take().unwrap() {
        w.event(event).unwrap();
    }
}

fn endpoint() -> (UnixStream, File) {
    let (reader, writer) = UnixStream::pair().unwrap();
    reader
        .set_read_timeout(Some(Duration::from_secs(1)))
        .unwrap();
    (reader, File::from(OwnedFd::from(writer)))
}

fn configure(w: &mut Window<'_, Recorder>, width: u32, height: u32) {
    w.event(message(TOPLEVEL, 0, &[width, height, 0])).unwrap();
    w.event(message(XDG_SURFACE, 0, &[77])).unwrap();
}

fn map_file() -> File {
    let source = include_str!("fixtures/us.xkb");
    let file = backing_file(&std::env::temp_dir(), source.len() + 1).unwrap();
    file.write_all_at(source.as_bytes(), 0).unwrap();
    file
}

/// Sends the US keymap through the socket, focuses the surface and
/// completes the modifier snapshot so presses translate.
fn focus_with_map(w: &mut Window<'_, Recorder>, peer: &UnixStream, keyboard: u32) {
    send_map(w, peer, keyboard);
    w.event(message(keyboard, 1, &[3, SURFACE, 0])).unwrap();
    w.event(message(keyboard, 4, &[4, 0, 0, 0, 0])).unwrap();
    w.event(message(keyboard, 5, &[25, 600])).unwrap();
}

fn send_map(w: &mut Window<'_, Recorder>, peer: &UnixStream, keyboard: u32) {
    let file = map_file();
    let mut sender = Connection::new(peer.try_clone().unwrap()).unwrap();
    let mut body = Builder::new();
    body.u32(1);
    body.u32(file.metadata().unwrap().len() as u32);
    sender.send(keyboard, 0, body, Some(&file)).unwrap();
    w.client().connection().read_more().unwrap();
    while let Some(event) = w.client().connection().take().unwrap() {
        w.event(event).unwrap();
    }
}

fn press(w: &mut Window<'_, Recorder>, keyboard: u32, serial: u32, key: u32) {
    w.event(message(keyboard, 3, &[serial, 0, key, 1])).unwrap();
}

fn release(w: &mut Window<'_, Recorder>, keyboard: u32, serial: u32, key: u32) {
    w.event(message(keyboard, 3, &[serial, 0, key, 0])).unwrap();
}

fn pixel(bytes: &[u8], width: usize, x: usize, y: usize) -> u32 {
    let at = (y * width + x) * 4;
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap()) & 0xff_ffff
}

fn fixed(pixels: i32) -> u32 {
    (pixels * 256) as u32
}

fn last<'w>(w: &'w Window<'_, Recorder>) -> Option<&'w Record> {
    w.handler().inputs.last()
}

#[test]
fn the_window_names_the_toplevel_and_lays_the_surface_out_on_configure() {
    let mut handler = Recorder::new();
    let (a, peer) = pair();
    let mut w = Window::new(&mut handler, a, std::env::temp_dir()).unwrap();
    assert_eq!(
        (w.surface().width, w.surface().height),
        (DEFAULT_WIDTH, DEFAULT_HEIGHT)
    );
    for event in [
        global(1, "wl_compositor", 4),
        global(2, "wl_shm", 1),
        global(3, "xdg_wm_base", 1),
    ] {
        w.event(event).unwrap();
    }
    drain(&peer);
    w.event(message(SYNC, 0, &[0])).unwrap();
    let (requests, _) = drain(&peer);
    let tail = &requests[requests.len() - 3..];
    assert_eq!(
        tail,
        [
            text_request(TOPLEVEL, 2, "Recorder"),
            text_request(TOPLEVEL, 3, "td-recorder"),
            message(SURFACE, 6, &[]),
        ],
        "the title, the app id and a commit close the binding"
    );
    // The binding hands the handler the default surface, so a paint is
    // never its first word of an extent; a configure lays the surface
    // out and is acknowledged; a zero axis keeps the current one.
    let initial = Record::Resize(DEFAULT_WIDTH, DEFAULT_HEIGHT);
    assert_eq!(
        w.handler().inputs.as_slice(),
        std::slice::from_ref(&initial)
    );
    configure(&mut w, 83, 35);
    assert_eq!(w.handler().inputs, [initial, Record::Resize(83, 35)]);
    assert_eq!(w.surface().width, 83);
    assert!(w.client().configured());
    assert_eq!(drain(&peer).0.last(), Some(&message(XDG_SURFACE, 4, &[77])));
    // A configure naming the extent the surface has says nothing to the
    // handler; the compositor sends one for activation.
    let seen = w.handler().inputs.len();
    configure(&mut w, 83, 35);
    assert_eq!(w.handler().inputs.len(), seen);
    configure(&mut w, 0, 64);
    assert_eq!(last(&w), Some(&Record::Resize(83, 64)));
    assert_eq!((w.surface().width, w.surface().height), (83, 64));
    // An extent the raster refuses keeps the last surface, is reported,
    // and delivers no resize for the surface the handler already has.
    let seen = w.handler().inputs.len();
    configure(&mut w, 9000, 64);
    assert_eq!(w.handler().inputs.len(), seen);
    assert_eq!(w.surface().width, 83);
    assert_eq!(w.handler().notices.len(), 1);
    assert!(w.handler().notices[0].starts_with("window extent refused"));
    configure(&mut w, 0, 0);
    assert_eq!(w.surface().width, 83, "the refused extent is forgotten");
    // The close request reaches the handler; the window stays while the
    // handler continues, hears the request again, and closes when the
    // handler quits on it.
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert_eq!(last(&w), Some(&Record::Close));
    assert!(!w.client().closed());
    let seen = w.handler().inputs.len();
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen + 1);
    assert!(!w.client().closed());
    w.handler_mut().quit_on = Some(Record::Close);
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert!(w.client().closed());
}

#[test]
fn image_renderer_keeps_each_slots_history_until_discard() {
    use td_ui::window::{image_renderer, TextRenderer};
    #[derive(Default)]
    struct Image {
        file: Option<File>,
        last: Option<u8>,
    }
    let mut driver = image_renderer(
        || Some(41),
        |size| size == (1, 1),
        |image: &mut Image, device, size, data, previous| {
            assert_eq!(device, 41);
            assert_eq!(size, (1, 1));
            assert_eq!(image.last, previous.map(|bytes| bytes[0]));
            image.last = Some(data[0]);
            let file = image
                .file
                .get_or_insert_with(|| File::open("/dev/null").unwrap());
            Some((file, 4))
        },
    );
    assert!(!driver.supports((1, 1)));
    assert!(driver.render(0, (1, 1), &[8], None).is_none());
    assert_eq!(driver.discover(), Some(41));
    assert!(driver.supports((1, 1)));
    assert!(!driver.supports((2, 1)));
    for (slot, value, previous) in [(0, 3, None), (1, 4, None), (0, 5, Some(3))] {
        let previous = previous.map(|v| [v]);
        let (_, pitch) = driver
            .render(
                slot,
                (1, 1),
                &[value],
                previous.as_ref().map(|v| v.as_slice()),
            )
            .unwrap();
        assert_eq!(pitch, 4);
    }
    driver.discard(0);
    assert!(driver.render(0, (1, 1), &[6], None).is_some());
    assert!(driver.render(1, (1, 1), &[7], Some(&[4])).is_some());
}

#[test]
fn renderer_import_release_and_failure_paint_each_frame_once() {
    struct Driver {
        files: [File; 2],
        calls: usize,
        discarded: bool,
    }
    impl td_ui::window::TextRenderer for Driver {
        fn discover(&mut self) -> Option<u64> {
            Some(128)
        }
        fn supports(&self, _: (usize, usize)) -> bool {
            true
        }
        fn render(
            &mut self,
            slot: usize,
            size: (usize, usize),
            data: &[u8],
            previous: Option<&[u8]>,
        ) -> Option<(&File, usize)> {
            assert_eq!(previous.is_some(), matches!(self.calls, 2..=4 | 8));
            if let Some(old) = previous {
                assert_eq!(old == data, self.calls != 3);
            }
            assert_eq!(slot, usize::from(matches!(self.calls, 5 | 6)));
            assert_eq!(size, (83, 35));
            assert_eq!(data.len(), td_ui::raster::RAMP_BYTES + 83 * 35 * 4);
            self.calls += 1;
            (self.calls < 9).then_some((&self.files[slot], 83 * 4))
        }
        fn discard(&mut self, slot: usize) {
            assert_eq!(slot, 0);
            self.discarded = true;
        }
    }
    let mut driver = Driver {
        files: std::array::from_fn(|_| backing_file(&std::env::temp_dir(), 83 * 35 * 4).unwrap()),
        calls: 0,
        discarded: false,
    };
    let mut handler = Recorder::new();
    let (window, peer, _, _) = fixture(&mut handler);
    let mut w = window.with_renderer(&mut driver);
    w.event(global(70, "zwp_linux_dmabuf_v1", 4)).unwrap();
    w.draw().unwrap();
    let (req, _) = drain(&peer);
    let get = req.last().unwrap();
    let feedback = Cursor::new(&get.payload).u32().unwrap();
    configure(&mut w, 83, 35);
    for _ in 0..3 {
        w.handler_mut().redraw = true;
        w.draw().unwrap();
        done(&mut w);
    }
    assert_eq!(drain(&peer).1.len(), 3);
    let table = backing_file(&std::env::temp_dir(), 16).unwrap();
    table.write_all_at(b"XR24", 0).unwrap();
    peer::push_descriptor(w.client().connection(), table.into()).unwrap();
    for (op, args) in [
        (1, &[16][..]),
        (2, &[8, 128, 0]),
        (4, &[8, 128, 0]),
        (5, &[2, 0]),
        (6, &[0]),
        (3, &[]),
        (0, &[]),
    ] {
        w.event(message(feedback, op, args)).unwrap();
    }
    assert!(w.client().dmabuf_enabled());
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 3, "no fallback slot, no paint");
    let free = w.client().buffers()[0].id();
    w.event(message(free, 0, &[])).unwrap();
    w.draw().unwrap();
    assert_eq!(pixel(w.client().pixels(), 83, 3, 3), BLUE);
    let shm = w.client().presented().unwrap();
    let (req, _) = drain(&peer);
    let create = req
        .iter()
        .find(|m| m.object == get.object && m.opcode == 1)
        .unwrap();
    let params = Cursor::new(&create.payload).u32().unwrap();
    let imported = 0xff00_0000;
    w.event(message(params, 0, &[imported])).unwrap();
    done(&mut w);
    w.event(message(shm, 0, &[])).unwrap();
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert_eq!(w.client().presented(), Some(imported));
    assert!(w.client().pixels().is_empty());
    let damage = || {
        let (requests, _) = drain(&peer);
        let request = requests
            .iter()
            .rev()
            .find(|m| m.object == SURFACE && m.opcode == 9)
            .unwrap();
        let mut args = Cursor::new(&request.payload);
        std::array::from_fn::<_, 4, _>(|_| args.u32().unwrap())
    };
    assert_eq!(damage(), [0, 0, 83, 35]);
    for (marker, row) in [(false, 0), (true, 22), (true, 0)] {
        done(&mut w);
        w.event(message(imported, 0, &[])).unwrap();
        w.handler_mut().marker = marker;
        w.handler_mut().redraw = true;
        w.draw().unwrap();
        assert_eq!(w.client().presented(), Some(imported));
        assert_eq!(damage(), [0, row, 83, 1]);
    }
    // Keep slot zero busy to force a second import and SHM commit.
    done(&mut w);
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    let shm = w.client().presented().unwrap();
    let (requests, _) = drain(&peer);
    let create = requests
        .iter()
        .find(|m| m.object == get.object && m.opcode == 1)
        .unwrap();
    let params = Cursor::new(&create.payload).u32().unwrap();
    w.event(message(params, 0, &[imported + 1])).unwrap();
    // Switching back can reuse surface damage but not slot one's input.
    for (release, attached, rows) in [(shm, imported + 1, 35), (imported, imported, 1)] {
        done(&mut w);
        w.event(message(release, 0, &[])).unwrap();
        w.handler_mut().redraw = true;
        w.draw().unwrap();
        assert_eq!(w.client().presented(), Some(attached));
        assert_eq!(damage(), [0, 0, 83, rows]);
    }
    done(&mut w);
    w.event(message(imported, 0, &[])).unwrap();
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert_eq!(pixel(w.client().pixels(), 83, 3, 3), BLUE);
    assert_eq!(pixel(w.client().pixels(), 83, 4, 22), BLUE);
    assert_eq!(w.handler().paints(), 12);
    drop(w);
    assert_eq!(driver.calls, 9);
    assert!(driver.discarded);
}

#[test]
fn the_window_presents_the_handlers_paint_when_it_is_dirty() {
    let mut handler = Recorder::new();
    let (mut w, peer, _, _) = fixture(&mut handler);
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 0, "nothing before a configure");
    configure(&mut w, 83, 35);
    drain(&peer);
    w.draw().unwrap();
    assert_eq!(
        w.handler().paints,
        [Surface::new(83, 35, Scale::default()).unwrap()]
    );
    let (requests, files) = drain(&peer);
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].metadata().unwrap().len(), 83 * 35 * 4);
    let mut bytes = vec![0; 83 * 35 * 4];
    files[0].read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(
        pixel(&bytes, 83, 82, 34),
        PAPER,
        "the paper reaches the corner"
    );
    assert_eq!(pixel(&bytes, 83, 3, 3), BLUE, "the corner fill is painted");
    assert_eq!(pixel(&bytes, 83, 8, 0), PAPER);
    assert!(
        requests
            .iter()
            .any(|m| m.object == SURFACE && m.opcode == 6),
        "the frame is committed"
    );
    // Clean after the present: with the frame in flight and nothing
    // changed, the next draws neither paint nor present.
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 1);
    done(&mut w);
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 1);
    // The handler asking for a redraw paints and presents again over the
    // same buffer once the compositor released it.
    let buffer = w.client().buffers()[0].id();
    w.event(message(buffer, 0, &[])).unwrap();
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 2);
    let (requests, files) = drain(&peer);
    assert!(files.is_empty(), "the buffer is reused");
    assert!(requests
        .iter()
        .any(|m| m.object == SURFACE && m.opcode == 6));
}

#[test]
fn physical_keys_pair_only_delivered_presses_even_when_repeating() {
    use NativeKey::*;
    let mut handler = Recorder::new();
    let (mut w, peer, k, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, k);
    w.handler_mut().physical.clear();
    w.tick(100).unwrap();
    let shift = Held {
        shift: true,
        ..Held::default()
    };
    let plain = Held::default();
    press(&mut w, k, 8, 42); // Shift alone translates to no chord.
    w.event(message(k, 4, &[9, 1, 0, 0, 0])).unwrap();
    press(&mut w, k, 10, 30);
    press(&mut w, k, 11, 30);
    w.end_turn(700, true).unwrap();
    release(&mut w, k, 12, 42);
    w.event(message(k, 4, &[13, 0, 0, 0, 0])).unwrap();
    press(&mut w, k, 14, 48);
    release(&mut w, k, 15, 30);
    release(&mut w, k, 16, 30);
    release(&mut w, k, 17, 48);
    w.end_turn(1600, true).unwrap();
    assert_eq!(
        w.handler().physical,
        [
            Press(30, "A".into(), false, shift),
            Press(30, "A".into(), true, shift),
            Press(48, "b".into(), false, plain),
            Release(30, plain),
            Release(48, plain),
        ]
    );
}

#[test]
fn physical_keys_end_on_map_focus_and_keyboard_loss() {
    use NativeKey::*;
    let mut handler = Recorder::new();
    let (mut w, peer, k, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, k);
    w.handler_mut().physical.clear();
    press(&mut w, k, 6, 30);
    send_map(&mut w, &peer, k);
    w.event(message(k, 4, &[7, 0, 0, 0, 0])).unwrap();
    release(&mut w, k, 8, 30);
    press(&mut w, k, 9, 30);
    w.event(message(k, 2, &[10, SURFACE])).unwrap();
    // An inherited held key is never a press to this focus.
    w.event(message(k, 1, &[11, SURFACE, 4, 30])).unwrap();
    w.event(message(k, 4, &[12, 0, 0, 0, 0])).unwrap();
    release(&mut w, k, 13, 30);
    press(&mut w, k, 14, 30);
    let seat = w.client().seat().unwrap();
    w.event(message(seat, 0, &[1])).unwrap();
    release(&mut w, k, 15, 30);
    assert_eq!(
        w.handler().physical,
        [
            Press(30, "a".into(), false, Held::default()),
            Cancel,
            Press(30, "a".into(), false, Held::default()),
            Cancel,
            Press(30, "a".into(), false, Held::default()),
            Cancel,
        ]
    );
}

#[test]
fn physical_keys_do_not_escape_the_key_list() {
    use NativeKey::*;
    let mut handler = Recorder::new();
    let (mut w, peer, k, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, k);
    w.handler_mut().physical.clear();
    press(&mut w, k, 6, 30);
    press(&mut w, k, 7, 59); // F1
    release(&mut w, k, 8, 59);
    press(&mut w, k, 9, 48);
    press(&mut w, k, 10, 1); // Escape
    release(&mut w, k, 11, 1);
    release(&mut w, k, 12, 48);
    release(&mut w, k, 13, 30);
    assert_eq!(
        w.handler().physical,
        [Press(30, "a".into(), false, Held::default()), Cancel]
    );
}

#[test]
fn presses_arrive_as_chords_repeat_at_the_turn_and_focus_follows_the_keyboard() {
    let mut handler = Recorder::new();
    let (mut w, peer, keyboard, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    assert_eq!(
        w.handler().inputs,
        [
            Record::Resize(DEFAULT_WIDTH, DEFAULT_HEIGHT),
            Record::Focus(true)
        ]
    );
    w.tick(100).unwrap();
    press(&mut w, keyboard, 9, 30);
    assert_eq!(last(&w), Some(&Record::Key("a".into(), false)));
    // Repeat is armed at the turn's clock; an idle turn before the delay
    // delivers nothing and waits for it, one at the due time delivers the
    // chord again, marked.
    w.end_turn(650, true).unwrap();
    assert_eq!(w.handler().inputs.len(), 3);
    assert_eq!(w.client().connection().wait(), Duration::from_millis(50));
    w.end_turn(700, true).unwrap();
    assert_eq!(w.handler().inputs.len(), 4);
    assert_eq!(last(&w), Some(&Record::Key("a".into(), true)));
    assert_eq!(w.handler().polls, [650, 700]);
    release(&mut w, keyboard, 10, 30);
    // A chord with modifiers is spelled as the keymap spells it; a bare
    // modifier is no press.
    w.event(message(keyboard, 4, &[11, 4, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 12, 46);
    assert_eq!(last(&w), Some(&Record::Key("C-c".into(), false)));
    release(&mut w, keyboard, 13, 46);
    w.event(message(keyboard, 4, &[14, 1, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 15, 106);
    assert_eq!(last(&w), Some(&Record::Key("S-Right".into(), false)));
    release(&mut w, keyboard, 16, 106);
    w.event(message(keyboard, 4, &[17, 0, 0, 0, 0])).unwrap();
    let seen = w.handler().inputs.len();
    press(&mut w, keyboard, 18, 29);
    release(&mut w, keyboard, 19, 29);
    assert_eq!(
        w.handler().inputs.len(),
        seen,
        "a bare modifier is no press"
    );
    w.event(message(keyboard, 2, &[20, SURFACE])).unwrap();
    assert_eq!(last(&w), Some(&Record::Focus(false)));
    // The handler quitting on an input closes the window.
    w.event(message(keyboard, 1, &[21, SURFACE, 0])).unwrap();
    w.event(message(keyboard, 4, &[22, 0, 0, 0, 0])).unwrap();
    w.handler_mut().quit_on = Some(Record::Key("q".into(), false));
    press(&mut w, keyboard, 23, 16);
    assert!(w.client().closed());
}

#[test]
fn the_theme_chord_repaints_in_the_next_theme_keeps_it_and_is_not_delivered() {
    let dir = std::env::temp_dir().join(format!("td-ui-window-theme-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join("td-recorder/theme");
    let mut handler = Recorder::new();
    let (w, peer, keyboard, _) = fixture(&mut handler);
    let mut w = w.with_theme_file(path.clone());
    assert_eq!(w.theme(), &SAND, "no file is the default");
    assert!(w.handler().notices.is_empty());
    focus_with_map(&mut w, &peer, keyboard);
    configure(&mut w, 40, 20);
    w.draw().unwrap();
    done(&mut w);
    let buffer = w.client().buffers()[0].id();
    w.event(message(buffer, 0, &[])).unwrap();
    // The one buffer's pool, which the repaint below reuses.
    let (_, mut files) = drain(&peer);
    let file = files.pop().unwrap();
    let seen = w.handler().inputs.len();
    // F12, no modifier held.
    w.event(message(keyboard, 4, &[30, 0, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 31, 88);
    release(&mut w, keyboard, 32, 88);
    assert_eq!(w.handler().inputs.len(), seen, "the window keeps the chord");
    assert_eq!(w.theme(), &HARBOR);
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "harbor\n");
    // Painted at once, in the theme's paper, though the handler asked
    // for nothing.
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 2);
    let mut bytes = vec![0; 40 * 20 * 4];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(pixel(&bytes, 40, 39, 19), HARBOR.map(PAPER));
    assert_eq!(pixel(&bytes, 40, 3, 3), BLUE, "the handler's own colour");
    // A second press moves on again, once: held past the repeat delay,
    // the key is no repeat and the handler still hears nothing.
    w.tick(10_000).unwrap();
    press(&mut w, keyboard, 33, 88);
    assert_eq!(w.theme(), &MOSS);
    w.end_turn(11_000, true).unwrap();
    w.end_turn(12_000, true).unwrap();
    assert_eq!(w.theme(), &MOSS);
    assert_eq!(w.handler().inputs.len(), seen);
    release(&mut w, keyboard, 34, 88);
    // With a modifier held it is another chord, the handler's.
    w.event(message(keyboard, 4, &[35, 1, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 36, 88);
    assert_eq!(last(&w), Some(&Record::Key("S-F12".into(), false)));
    assert_eq!(w.theme(), &MOSS);
    release(&mut w, keyboard, 37, 88);
    // A window given the kept file starts in its theme.
    drop(w);
    let mut handler = Recorder::new();
    let (w, _peer, _, _) = fixture(&mut handler);
    let w = w.with_theme_file(path.clone());
    assert_eq!(w.theme(), &MOSS);
    // A file naming no theme is the default, with a notice.
    std::fs::write(&path, "plaid").unwrap();
    let mut handler = Recorder::new();
    let (w, _peer, _, _) = fixture(&mut handler);
    let w = w.with_theme_file(path.clone());
    assert_eq!(w.theme(), &SAND);
    assert_eq!(w.handler().notices.len(), 1);
    assert!(w.handler().notices[0].contains("names no theme"));
    drop(w);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// F1 shows the key list over the handler's frame; while it is open the
/// list takes every press but F12, repeats included, and the wheel
/// scrolls it; the left button's press closes it, reaching nobody, nor
/// do the release after it and a held key's repeat, and the right
/// button's is nothing; Escape closes it,
/// and the handler's own help key opens it through `take_show_keys`.
#[test]
fn f1_shows_the_key_list_over_the_frame_and_keeps_its_keys_until_closed() {
    const F1: u32 = 59;
    const ESCAPE: u32 = 1;
    const J: u32 = 36;
    const X: u32 = 45;
    let mut handler = Recorder::new();
    let rows: Vec<(&'static str, &'static str)> = vec![("x", "record an x"); 40];
    handler.keys = vec![Section::new("Recorder", &rows)];
    handler.help_on = Some("x".into());
    let (mut w, peer, keyboard, pointer) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    configure(&mut w, 400, 240);
    w.draw().unwrap();
    done(&mut w);
    let buffer = w.client().buffers()[0].id();
    w.event(message(buffer, 0, &[])).unwrap();
    let (_, mut files) = drain(&peer);
    let file = files.pop().unwrap();
    let seen = w.handler().inputs.len();
    w.event(message(keyboard, 4, &[30, 0, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 31, F1);
    release(&mut w, keyboard, 32, F1);
    assert!(w.help().is_open());
    assert_eq!(w.handler().inputs.len(), seen, "the window keeps F1");
    // Painted at once: the panel's title bar over the handler's frame,
    // which still shows in the margin around it.
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 2);
    let mut bytes = vec![0; 400 * 240 * 4];
    file.read_exact_at(&mut bytes, 0).unwrap();
    assert_eq!(
        w.handler().submitted,
        1,
        "the overlay obscures the second paint"
    );
    let panel = keys::Panel::new(w.surface()).unwrap();
    let title = panel.title;
    assert_eq!(
        pixel(&bytes, 400, title.x as usize + 2, title.y as usize + 1),
        SELECTED
    );
    assert_eq!(pixel(&bytes, 400, 3, 3), BLUE, "the handler's frame");
    // The list's keys are the list's: j scrolls it, a repeat of it
    // scrolls again, and x, the handler's, reaches nobody.
    press(&mut w, keyboard, 33, J);
    assert_eq!(w.help().first(), 1);
    w.end_turn(10_000, true).unwrap();
    w.end_turn(11_000, true).unwrap();
    assert!(w.help().first() > 1, "the repeat scrolls the list");
    release(&mut w, keyboard, 34, J);
    press(&mut w, keyboard, 35, X);
    release(&mut w, keyboard, 36, X);
    assert_eq!(w.handler().inputs.len(), seen);
    // The wheel scrolls it.
    w.event(message(pointer, 0, &[37, SURFACE, fixed(200), fixed(120)]))
        .unwrap();
    let before = w.help().first();
    w.event(message(pointer, 8, &[0, 1])).unwrap();
    w.event(message(pointer, 4, &[0, 0, fixed(15)])).unwrap();
    w.event(message(pointer, 5, &[])).unwrap();
    assert_eq!(w.help().first(), before + 3);
    // F12 is still the window's theme chord.
    press(&mut w, keyboard, 38, 88);
    release(&mut w, keyboard, 39, 88);
    assert_eq!(w.theme(), &HARBOR);
    assert!(w.help().is_open());
    // A left press closes it and reaches nobody, nor does the release
    // after it; the frame is painted again without it. j, held through
    // the press with its repeat armed, repeats nowhere after.
    press(&mut w, keyboard, 142, J);
    done(&mut w);
    w.draw().unwrap();
    done(&mut w);
    let paints = w.handler().paints();
    w.event(message(pointer, 3, &[40, 0, 0x110, 1])).unwrap();
    assert!(!w.help().is_open());
    w.event(message(pointer, 3, &[41, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), paints + 1, "closing repaints");
    assert_eq!(w.handler().submitted, 2);
    w.end_turn(12_000, true).unwrap();
    w.end_turn(13_000, true).unwrap();
    assert_eq!(w.handler().inputs.len(), seen, "the held j repeats nowhere");
    release(&mut w, keyboard, 143, J);
    let ids: Vec<u32> = w.client().buffers().iter().map(|b| b.id()).collect();
    for id in ids {
        w.event(message(id, 0, &[])).unwrap();
    }
    press(&mut w, keyboard, 140, F1);
    release(&mut w, keyboard, 141, F1);
    assert!(w.help().is_open());
    // A right press neither closes it, which only the left button does
    // as in every window, nor asks for a context menu under it.
    w.event(message(pointer, 3, &[144, 0, 0x111, 1])).unwrap();
    assert!(w.help().is_open());
    assert_eq!(w.handler().inputs.len(), seen);
    w.event(message(pointer, 3, &[145, 0, 0x111, 0])).unwrap();
    // Escape closes it, and x is the handler's again; there it asks for
    // the list, which opens from its top.
    press(&mut w, keyboard, 42, ESCAPE);
    release(&mut w, keyboard, 43, ESCAPE);
    assert!(!w.help().is_open());
    assert_eq!(w.handler().inputs.len(), seen);
    press(&mut w, keyboard, 44, X);
    assert_eq!(last(&w), Some(&Record::Key("x".into(), false)));
    assert!(w.help().is_open());
    assert_eq!(w.help().first(), 0);
    release(&mut w, keyboard, 45, X);
    // F1 closes it as it opened it, reaching nobody, and the frame is
    // painted again without it: the frame before it is presented and
    // done, so only the close leaves the window dirty.
    let seen = w.handler().inputs.len();
    done(&mut w);
    let painted = w.handler().paints();
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), painted + 1);
    done(&mut w);
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), painted + 1, "nothing left to paint");
    press(&mut w, keyboard, 46, F1);
    assert!(!w.help().is_open());
    assert_eq!(w.handler().inputs.len(), seen);
    let paints = w.handler().paints();
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), paints + 1, "closing repaints");
    assert_eq!(w.handler().submitted, 3);
    release(&mut w, keyboard, 47, F1);
    // A drag under way when the list opens ends there: the handler hears
    // it cancelled, and neither the motion nor the release after.
    w.event(message(pointer, 3, &[48, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(
            PointerPhase::Press,
            200,
            120,
            false,
            false
        ))
    );
    press(&mut w, keyboard, 49, F1);
    assert_eq!(last(&w), Some(&Record::CancelPointer));
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 2, &[50, fixed(210), fixed(130)]))
        .unwrap();
    w.event(message(pointer, 3, &[51, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
}

/// The open list is laid out again for a surface that changes under it,
/// a narrower one wrapping its lines, and its first line is held to the
/// last page before a paint; a handler's poll may open it too.
#[test]
fn the_key_list_follows_the_surface_and_a_poll_may_open_it() {
    const F1: u32 = 59;
    const END: u32 = 107;
    let mut handler = Recorder::new();
    let rows: Vec<(&'static str, &'static str)> =
        vec![("x", "record an x, and say so in a line long enough to wrap"); 30];
    handler.keys = vec![Section::new("Recorder", &rows)];
    let (mut w, peer, keyboard, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    configure(&mut w, 800, 240);
    w.draw().unwrap();
    done(&mut w);
    w.event(message(keyboard, 4, &[30, 0, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 31, F1);
    release(&mut w, keyboard, 32, F1);
    press(&mut w, keyboard, 33, END);
    release(&mut w, keyboard, 34, END);
    let wide = w.help().first();
    assert!(wide > 0);
    // Narrower, the rows wrap, so there are more lines and End's first
    // line is no longer the last page's.
    configure(&mut w, 300, 240);
    press(&mut w, keyboard, 35, END);
    release(&mut w, keyboard, 36, END);
    let narrow = w.help().first();
    assert!(
        narrow > wide,
        "{narrow} lines past {wide}: the rows wrapped"
    );
    // Taller, the page grows and a paint holds the first line to it.
    configure(&mut w, 300, 600);
    w.draw().unwrap();
    assert!(w.help().first() < narrow, "clamped to the taller page");
    done(&mut w);
    press(&mut w, keyboard, 37, F1);
    assert!(!w.help().is_open());
    // A poll that asks for the list opens it.
    w.handler_mut().show_keys = true;
    w.end_turn(20_000, false).unwrap();
    assert!(w.help().is_open());
}

/// Motion with no button held reaches the handler's `motion`, on a
/// change only, and never as input; a press, a context press and leaving
/// end it, and a drag carries none.
#[test]
fn motion_without_a_button_is_told_apart_from_input() {
    let mut handler = Recorder::new();
    let (mut w, _peer, _keyboard, pointer) = fixture(&mut handler);
    configure(&mut w, 800, 480);
    let inputs = w.handler().inputs.len();
    w.event(message(pointer, 0, &[2, SURFACE, fixed(20), fixed(35)]))
        .unwrap();
    w.event(message(pointer, 2, &[0, fixed(30), fixed(40)]))
        .unwrap();
    w.event(message(pointer, 2, &[0, fixed(30) + 100, fixed(40)]))
        .unwrap();
    assert_eq!(
        w.handler().motions,
        [Some((20, 35)), Some((30, 40))],
        "a move within a pixel is no change"
    );
    assert_eq!(w.handler().inputs.len(), inputs, "motion is no input");
    // A press ends it; the drag that follows is input, not motion; the
    // release tells where the pointer is without its moving.
    w.event(message(pointer, 3, &[3, 0, 0x110, 1])).unwrap();
    w.event(message(pointer, 2, &[0, fixed(50), fixed(40)]))
        .unwrap();
    assert_eq!(w.handler().motions.last(), Some(&None));
    assert_eq!(w.handler().motions.len(), 3);
    w.event(message(pointer, 3, &[4, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().motions.last(), Some(&Some((50, 40))));
    // Leaving ends it, and entering again at the same place begins it.
    w.event(message(pointer, 1, &[6, SURFACE])).unwrap();
    assert_eq!(w.handler().motions.last(), Some(&None));
    w.event(message(pointer, 0, &[7, SURFACE, fixed(50), fixed(40)]))
        .unwrap();
    assert_eq!(w.handler().motions.last(), Some(&Some((50, 40))));
    // The pointer capability going ends it.
    let seat = w.client().seat().unwrap();
    w.event(message(seat, 0, &[2])).unwrap();
    assert_eq!(w.handler().motions.last(), Some(&None));
    assert_eq!(
        w.handler().inputs.len(),
        inputs + 3,
        "the press, its drag and its release"
    );
}

/// The key list opening ends the motion, and its closing tells where the
/// pointer is again, without its moving.
#[test]
fn the_key_list_ends_motion_until_it_closes() {
    const F1: u32 = 59;
    const ESCAPE: u32 = 1;
    let mut handler = Recorder::new();
    handler.keys = vec![Section::new("Recorder", &[("x", "record an x")])];
    let (mut w, peer, keyboard, pointer) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    configure(&mut w, 800, 480);
    w.event(message(keyboard, 4, &[30, 0, 0, 0, 0])).unwrap();
    w.event(message(pointer, 0, &[2, SURFACE, fixed(20), fixed(35)]))
        .unwrap();
    assert_eq!(w.handler().motions, [Some((20, 35))]);
    press(&mut w, keyboard, 31, F1);
    release(&mut w, keyboard, 32, F1);
    assert!(w.help().is_open());
    assert_eq!(w.handler().motions, [Some((20, 35)), None]);
    w.event(message(pointer, 2, &[0, fixed(30), fixed(35)]))
        .unwrap();
    assert_eq!(w.handler().motions.len(), 2, "none while it is open");
    press(&mut w, keyboard, 33, ESCAPE);
    release(&mut w, keyboard, 34, ESCAPE);
    assert!(!w.help().is_open());
    assert_eq!(w.handler().motions.last(), Some(&Some((30, 35))));
    // A poll that opens it ends the motion too.
    w.handler_mut().show_keys = true;
    w.end_turn(20_000, false).unwrap();
    assert!(w.help().is_open());
    assert_eq!(w.handler().motions.last(), Some(&None));
}

/// A handler that takes nothing but what every handler must.
struct Plain;

impl Handler for Plain {
    fn app_id(&self) -> &str {
        "td-plain"
    }
    fn title(&self) -> &str {
        "Plain"
    }
    fn input(&mut self, _: Input<'_>, _: &mut dyn Clipboard) -> Flow {
        Flow::Continue
    }
    fn poll(&mut self, _: u64) -> Flow {
        Flow::Continue
    }
    fn wait_ms(&self, _: u64) -> u64 {
        1000
    }
    fn needs_redraw(&self) -> bool {
        false
    }
    fn paint(&mut self, _: &mut Raster<'_, '_>, _: Surface) -> td_ui::wayland::Result<()> {
        Ok(())
    }
}

/// The middle button's press goes to a handler that takes it, where the
/// pointer is, but not while the left is held or the key list is open,
/// and its release is nothing; a handler that does not take it hears
/// nothing, no other input among it, as before the button was taken.
#[test]
fn the_middle_button_reaches_only_a_handler_that_takes_it() {
    assert_eq!(
        Plain.middle(3, 4),
        Flow::Continue,
        "the default does nothing"
    );
    let mut handler = Recorder::new();
    let (mut w, _peer, _keyboard, pointer) = fixture(&mut handler);
    configure(&mut w, 800, 480);
    w.event(message(pointer, 0, &[2, SURFACE, fixed(20), fixed(35)]))
        .unwrap();
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[3, 0, 0x112, 1])).unwrap();
    w.event(message(pointer, 3, &[4, 0, 0x112, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen, "not taken, nothing heard");
    w.handler_mut().middle = true;
    w.event(message(pointer, 3, &[5, 0, 0x112, 1])).unwrap();
    assert_eq!(last(&w), Some(&Record::Middle(20, 35)));
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[6, 0, 0x112, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen, "its release is nothing");
    // While the left button is held, a middle press is nothing.
    w.event(message(pointer, 3, &[7, 0, 0x110, 1])).unwrap();
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[8, 0, 0x112, 1])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.event(message(pointer, 3, &[9, 0, 0x110, 0])).unwrap();
    // Nor while the key list is open.
    w.handler_mut().show_keys = true;
    w.end_turn(20_000, false).unwrap();
    assert!(w.help().is_open());
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[10, 0, 0x112, 1])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    assert!(w.help().is_open(), "nor does it close the list");
    // A handler may close the window from it.
    w.event(message(pointer, 3, &[11, 0, 0x110, 1])).unwrap();
    w.event(message(pointer, 3, &[12, 0, 0x110, 0])).unwrap();
    w.handler_mut().quit_on = Some(Record::Middle(20, 35));
    w.event(message(pointer, 3, &[13, 0, 0x112, 1])).unwrap();
    assert!(w.client().closed());
}

#[test]
fn the_left_button_presses_drags_and_releases_in_surface_pixels_with_shift() {
    let mut handler = Recorder::new();
    let (mut w, peer, keyboard, pointer) = fixture(&mut handler);
    configure(&mut w, 800, 480);
    // A button before entering is nothing; a press after entering lands
    // at the pointer, given in 24.8 fixed point, rounded down.
    w.event(message(pointer, 3, &[1, 0, 0x110, 1])).unwrap();
    assert_eq!(w.handler().inputs.len(), 2);
    w.event(message(
        pointer,
        0,
        &[2, SURFACE, fixed(20) + 128, fixed(35)],
    ))
    .unwrap();
    assert_eq!(w.handler().inputs.len(), 2, "entering is no drag");
    w.event(message(pointer, 3, &[3, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 20, 35, false, false))
    );
    // Motion while held is a drag, past the edge signed; a second press
    // while held is nothing; the release ends it where the pointer is.
    w.event(message(pointer, 2, &[0, fixed(-5), fixed(40)]))
        .unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Move, -5, 40, false, false))
    );
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[4, 0, 0x110, 1])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.event(message(pointer, 3, &[5, 0, 0x110, 0])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(
            PointerPhase::Release,
            -5,
            40,
            false,
            false
        ))
    );
    // Motion without the button and a release without a press are
    // nothing; the right button's press asks for a context menu where
    // the pointer is, and its release is nothing.
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 2, &[0, fixed(30), fixed(30)]))
        .unwrap();
    w.event(message(pointer, 3, &[6, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.event(message(pointer, 3, &[7, 0, 0x111, 1])).unwrap();
    assert_eq!(last(&w), Some(&Record::Context(30, 30)));
    w.event(message(pointer, 3, &[8, 0, 0x111, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen + 1);
    // While the left button is held, a right press is nothing.
    w.event(message(pointer, 3, &[61, 0, 0x110, 1])).unwrap();
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[62, 0, 0x111, 1])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.event(message(pointer, 3, &[63, 0, 0x110, 0])).unwrap();
    // Leaving while held cancels the drag without a release.
    w.event(message(pointer, 3, &[9, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 30, 30, false, false))
    );
    w.event(message(pointer, 1, &[10, SURFACE])).unwrap();
    assert_eq!(last(&w), Some(&Record::CancelPointer));
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 3, &[11, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen, "no release after a cancel");
    // Shift held under a focused, synchronized keyboard extends the press.
    focus_with_map(&mut w, &peer, keyboard);
    w.event(message(keyboard, 4, &[12, 1, 0, 0, 0])).unwrap();
    w.event(message(pointer, 0, &[13, SURFACE, fixed(50), fixed(60)]))
        .unwrap();
    w.event(message(pointer, 3, &[14, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 50, 60, true, false))
    );
    w.event(message(pointer, 3, &[15, 0, 0x110, 0])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(
            PointerPhase::Release,
            50,
            60,
            false,
            false
        ))
    );
    // Control held follows, with Shift or without, and neither reaches a
    // release or a drag.
    w.event(message(keyboard, 4, &[15, 4, 0, 0, 0])).unwrap();
    w.event(message(pointer, 3, &[15, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 50, 60, false, true))
    );
    w.event(message(pointer, 2, &[0, fixed(51), fixed(60)]))
        .unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Move, 51, 60, false, false))
    );
    w.event(message(pointer, 3, &[15, 0, 0x110, 0])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(
            PointerPhase::Release,
            51,
            60,
            false,
            false
        ))
    );
    w.event(message(keyboard, 4, &[15, 5, 0, 0, 0])).unwrap();
    w.event(message(pointer, 3, &[15, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 51, 60, true, true))
    );
    w.event(message(pointer, 3, &[15, 0, 0x110, 0])).unwrap();
    // Unfocused, nothing is held.
    w.event(message(keyboard, 2, &[15, SURFACE])).unwrap();
    w.event(message(pointer, 3, &[15, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 51, 60, false, false))
    );
    w.event(message(pointer, 3, &[15, 0, 0x110, 0])).unwrap();
    w.event(message(keyboard, 1, &[15, SURFACE, 0])).unwrap();
    w.event(message(keyboard, 4, &[15, 0, 0, 0, 0])).unwrap();
    // Losing the pointer capability while held cancels the drag; the
    // keyboard stays, so focus does not move.
    w.event(message(pointer, 3, &[16, 0, 0x110, 1])).unwrap();
    let seat = w.client().seat().unwrap();
    w.event(message(seat, 0, &[2])).unwrap();
    assert_eq!(last(&w), Some(&Record::CancelPointer));
    let seen = w.handler().inputs.len();
    w.event(message(seat, 0, &[3])).unwrap();
    let pointer = w.client().pointer().unwrap();
    w.event(message(pointer, 3, &[17, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen, "no release after a cancel");
    // A handler that quits on the cancel a resize makes hears nothing of
    // the resize, nor of anything after.
    w.event(message(pointer, 0, &[18, SURFACE, fixed(50), fixed(60)]))
        .unwrap();
    w.event(message(pointer, 3, &[18, 0, 0x110, 1])).unwrap();
    w.handler_mut().quit_on = Some(Record::CancelPointer);
    let seen = w.handler().inputs.len();
    configure(&mut w, 640, 400);
    assert!(w.client().closed());
    assert_eq!(w.handler().inputs.len(), seen + 1);
    assert_eq!(last(&w), Some(&Record::CancelPointer));
    w.event(message(keyboard, 2, &[19, SURFACE])).unwrap();
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen + 1, "closed: nothing more");
}

#[test]
fn control_held_over_the_surface_hands_the_handler_the_pointer_on_a_change() {
    let mut handler = Recorder::new();
    let (mut w, peer, keyboard, pointer) = fixture(&mut handler);
    configure(&mut w, 800, 480);
    w.event(message(pointer, 0, &[2, SURFACE, fixed(20), fixed(35)]))
        .unwrap();
    focus_with_map(&mut w, &peer, keyboard);
    // Shift alone is no hover; Control, with Shift or without, is.
    w.event(message(keyboard, 4, &[5, 1, 0, 0, 0])).unwrap();
    assert!(w.handler().hovers.is_empty());
    w.event(message(keyboard, 4, &[6, 5, 0, 0, 0])).unwrap();
    assert_eq!(w.handler().hovers, [Some((20, 35))]);
    w.event(message(keyboard, 4, &[7, 4, 0, 0, 0])).unwrap();
    assert_eq!(w.handler().hovers.len(), 1, "Shift let go moves nothing");
    // Motion to another pixel is one; within the pixel it is none.
    w.event(message(pointer, 2, &[0, fixed(30), fixed(40)]))
        .unwrap();
    w.event(message(pointer, 2, &[0, fixed(30) + 128, fixed(40)]))
        .unwrap();
    assert_eq!(w.handler().hovers, [Some((20, 35)), Some((30, 40))]);
    // A press and its drag leave it running; the press still follows.
    w.event(message(pointer, 3, &[8, 0, 0x110, 1])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(PointerPhase::Press, 30, 40, false, true))
    );
    w.event(message(pointer, 2, &[0, fixed(31), fixed(40)]))
        .unwrap();
    w.event(message(pointer, 3, &[9, 0, 0x110, 0])).unwrap();
    assert_eq!(w.handler().hovers.last(), Some(&Some((31, 40))));
    // Control let go ends it, and nothing more comes while it is up.
    w.event(message(keyboard, 4, &[10, 0, 0, 0, 0])).unwrap();
    w.event(message(pointer, 2, &[0, fixed(50), fixed(60)]))
        .unwrap();
    assert_eq!(w.handler().hovers.len(), 4);
    assert_eq!(w.handler().hovers.last(), Some(&None));
    // Leaving ends it; entering with Control held begins it again.
    w.event(message(keyboard, 4, &[11, 4, 0, 0, 0])).unwrap();
    w.event(message(pointer, 1, &[12, SURFACE])).unwrap();
    assert_eq!(&w.handler().hovers[4..], [Some((50, 60)), None]);
    w.event(message(pointer, 0, &[13, SURFACE, fixed(5), fixed(6)]))
        .unwrap();
    assert_eq!(w.handler().hovers.last(), Some(&Some((5, 6))));
    // Focus lost ends it: an unfocused keyboard holds nothing. Focus
    // back with Control in the snapshot begins it again.
    w.event(message(keyboard, 2, &[14, SURFACE])).unwrap();
    assert_eq!(w.handler().hovers.last(), Some(&None));
    w.event(message(keyboard, 1, &[15, SURFACE, 0])).unwrap();
    w.event(message(keyboard, 4, &[16, 4, 0, 0, 0])).unwrap();
    assert_eq!(w.handler().hovers.last(), Some(&Some((5, 6))));
    // The pointer capability going ends it.
    let seat = w.client().seat().unwrap();
    w.event(message(seat, 0, &[2])).unwrap();
    assert_eq!(w.handler().hovers.last(), Some(&None));
    assert_eq!(w.handler().hovers.len(), 10);
}

#[test]
fn wheel_frames_arrive_in_cells_while_the_pointer_is_inside() {
    let mut handler = Recorder::new();
    let (mut w, _peer, _, pointer) = fixture(&mut handler);
    configure(&mut w, 800, 480);
    w.event(message(pointer, 0, &[2, SURFACE, fixed(20), fixed(35)]))
        .unwrap();
    // Three rows per discrete step, smooth distance in cells with a
    // remainder carried, nothing for an empty frame.
    w.event(message(pointer, 8, &[0, 1])).unwrap();
    w.event(message(pointer, 4, &[0, 0, fixed(15)])).unwrap();
    w.event(message(pointer, 5, &[])).unwrap();
    assert_eq!(last(&w), Some(&Record::Wheel(3, 0)));
    w.event(message(pointer, 4, &[0, 0, fixed(40)])).unwrap();
    w.event(message(pointer, 5, &[])).unwrap();
    assert_eq!(last(&w), Some(&Record::Wheel(2, 0)));
    w.event(message(pointer, 4, &[0, 1, fixed(-8)])).unwrap();
    w.event(message(pointer, 5, &[])).unwrap();
    assert_eq!(last(&w), Some(&Record::Wheel(0, -1)));
    let seen = w.handler().inputs.len();
    w.event(message(pointer, 5, &[])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    // Leaving drops accumulated travel, and axes outside are nothing.
    w.event(message(pointer, 4, &[0, 0, fixed(12)])).unwrap();
    w.event(message(pointer, 1, &[7, SURFACE])).unwrap();
    w.event(message(pointer, 4, &[0, 0, fixed(12)])).unwrap();
    w.event(message(pointer, 5, &[])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
}

#[test]
fn every_turn_polls_the_handler_under_its_bounded_wait_and_it_may_quit() {
    let mut handler = Recorder::new();
    let (mut w, peer, _, _) = fixture(&mut handler);
    w.end_turn(10, false).unwrap();
    assert_eq!(w.handler().polls, [10]);
    assert_eq!(
        w.client().connection().wait(),
        IDLE_WAIT,
        "a long wait is capped at the client's idle wait"
    );
    w.handler_mut().wait = 0;
    w.end_turn(20, true).unwrap();
    assert_eq!(w.client().connection().wait(), Duration::from_millis(1));
    w.handler_mut().wait = 40;
    w.end_turn(30, true).unwrap();
    assert_eq!(w.client().connection().wait(), Duration::from_millis(40));
    // Losing the keyboard capability is a focus loss only for a window
    // that had focus: a keyboard that was never there is not one lost.
    let seat = w.client().seat().unwrap();
    let seen = w.handler().inputs.len();
    w.event(message(seat, 0, &[1])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.event(message(seat, 0, &[3])).unwrap();
    let keyboard = w.client().keyboard().unwrap();
    focus_with_map(&mut w, &peer, keyboard);
    assert_eq!(last(&w), Some(&Record::Focus(true)));
    w.event(message(seat, 0, &[1])).unwrap();
    assert_eq!(last(&w), Some(&Record::Focus(false)));
    let seen = w.handler().inputs.len();
    w.event(message(seat, 0, &[0])).unwrap();
    assert_eq!(w.handler().inputs.len(), seen, "lost once");
    let wait = w.client().connection().wait();
    let queries = w.handler().redraw_queries.get();
    w.handler_mut().wait = 5;
    w.handler_mut().quit_at_poll = Some(40);
    w.end_turn(40, true).unwrap();
    assert!(w.client().closed());
    w.end_turn(50, true).unwrap();
    assert_eq!(w.client().connection().wait(), wait, "no wait after quit");
    w.draw().unwrap();
    assert_eq!(w.handler().redraw_queries.get(), queries);
    assert_eq!(
        w.handler().polls,
        [10, 20, 30, 40],
        "a closed window stops polling"
    );
}

#[test]
fn the_loop_runs_a_handler_over_a_socket_until_it_quits() {
    let (client, mut peer) = UnixStream::pair().unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
    let worker = std::thread::spawn(move || {
        let mut handler = Recorder::new();
        handler.quit_on = Some(Record::Close);
        let result = run(&mut handler, client, std::env::temp_dir(), None);
        (result, handler)
    });
    let mut handshake = [0; 24];
    peer.read_exact(&mut handshake).unwrap();
    let mut events = Vec::new();
    for event in [
        global(1, "wl_compositor", 4),
        global(2, "wl_shm", 1),
        global(3, "xdg_wm_base", 1),
        message(SYNC, 0, &[0]),
        message(SHM, 0, &[1]),
        message(TOPLEVEL, 0, &[32, 16, 0]),
        message(XDG_SURFACE, 0, &[5]),
    ] {
        let mut body = Builder::new();
        for word in event.payload.as_chunks::<4>().0 {
            body.u32(u32::from_ne_bytes(*word));
        }
        events.extend(body.message(event.object, event.opcode).unwrap());
    }
    peer.write_all(&events).unwrap();
    let mut pending = Vec::new();
    let mut callback = None;
    while callback.is_none() {
        let mut buf = [0; 1024];
        let n = peer.read(&mut buf).unwrap();
        assert_ne!(n, 0);
        pending.extend_from_slice(&buf[..n]);
        while let Some(m) = wire::take(&mut pending).unwrap() {
            if (m.object, m.opcode) == (SURFACE, 3) {
                callback = Some(Cursor::new(&m.payload).u32().unwrap());
            }
        }
    }
    let callback = callback.unwrap();
    let mut events = Vec::new();
    for event in [
        message(callback, 0, &[1]),
        message(DISPLAY, 1, &[callback]),
        message(TOPLEVEL, 1, &[]),
    ] {
        let mut body = Builder::new();
        for word in event.payload.as_chunks::<4>().0 {
            body.u32(u32::from_ne_bytes(*word));
        }
        events.extend(body.message(event.object, event.opcode).unwrap());
    }
    peer.write_all(&events).unwrap();
    let (result, handler) = worker.join().unwrap();
    result.unwrap();
    assert_eq!(handler.paints(), 1);
    assert_eq!(
        handler.inputs,
        [
            Record::Resize(DEFAULT_WIDTH, DEFAULT_HEIGHT),
            Record::Resize(32, 16),
            Record::Close
        ]
    );
    assert!(!handler.polls.is_empty());
}

#[test]
fn a_scrub_zeroes_released_frames_now_and_an_attached_one_on_release() {
    let mut handler = Recorder::new();
    let (mut w, peer, _, _) = fixture(&mut handler);
    configure(&mut w, 83, 35);
    drain(&peer);
    w.draw().unwrap();
    let (_, files) = drain(&peer);
    let file = &files[0];
    let size = 83 * 35 * 4;
    let read = |file: &File| {
        let mut bytes = vec![0; size];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    let blank = vec![0; size];
    assert_ne!(read(file), blank, "the frame is in the buffer");
    // Attached: the scrub waits for the compositor's release.
    w.handler_mut().scrub = true;
    w.end_turn(10, true).unwrap();
    assert!(!w.handler().scrub, "asked once");
    assert!(
        w.client().pixels().iter().all(|&b| b == 0),
        "the raster's pixels"
    );
    assert_ne!(read(file), blank, "an attached buffer is the compositor's");
    let buffer = w.client().buffers()[0].id();
    w.event(message(buffer, 0, &[])).unwrap();
    assert_eq!(read(file), blank, "zeroed on release");
    // Released: zeroed at once, and the next frame paints as usual.
    done(&mut w);
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert_ne!(read(file), blank);
    w.event(message(buffer, 0, &[])).unwrap();
    assert_ne!(read(file), blank, "no scrub asked, none done");
    w.handler_mut().scrub = true;
    w.end_turn(20, true).unwrap();
    assert_eq!(read(file), blank);
    // A closed window is not asked.
    w.handler_mut().quit_at_poll = Some(30);
    w.end_turn(30, true).unwrap();
    w.handler_mut().scrub = true;
    w.end_turn(40, true).unwrap();
    assert!(w.handler().scrub);
}

#[test]
fn an_input_asks_a_scrub_and_closing_zeroes_the_attached_buffer() {
    let mut handler = Recorder::new();
    let (mut w, peer, keyboard, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    configure(&mut w, 83, 35);
    drain(&peer);
    w.draw().unwrap();
    let (_, files) = drain(&peer);
    let file = &files[0];
    let size = 83 * 35 * 4;
    let read = |file: &File| {
        let mut bytes = vec![0; size];
        file.read_exact_at(&mut bytes, 0).unwrap();
        bytes
    };
    let blank = vec![0; size];
    assert_ne!(read(file), blank);
    // An input's turn asks as a poll's does.
    w.handler_mut().scrub = true;
    press(&mut w, keyboard, 9, 30);
    assert!(!w.handler().scrub, "asked after the input");
    assert!(w.client().pixels().iter().all(|&b| b == 0));
    assert_ne!(read(file), blank, "still attached");
    // Closing with the buffer still attached zeroes it: no release follows.
    w.handler_mut().quit_on = Some(Record::Close);
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert!(w.client().closed());
    assert_eq!(read(file), blank, "zeroed at close");
}

/// Completes the outstanding frame callback.
fn done(w: &mut Window<'_, Recorder>) {
    let id = w.client().frame_callback().unwrap();
    w.event(message(id, 0, &[0])).unwrap();
    w.event(message(DISPLAY, 1, &[id])).unwrap();
}

#[test]
fn a_repeat_due_after_the_window_closed_is_not_delivered() {
    let mut handler = Recorder::new();
    let (mut w, peer, keyboard, _) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    w.tick(100).unwrap();
    press(&mut w, keyboard, 9, 30);
    w.handler_mut().quit_on = Some(Record::Close);
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert!(w.client().closed());
    let seen = w.handler().inputs.len();
    w.end_turn(700, true).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    assert_eq!(last(&w), Some(&Record::Close));
}

#[test]
fn a_frame_refused_for_want_of_a_buffer_leaves_the_window_dirty() {
    let mut handler = Recorder::new();
    let (mut w, peer, _, _) = fixture(&mut handler);
    configure(&mut w, 83, 35);
    // Three frames presented and completed but never released hold every
    // buffer busy; the fourth frame finds none, so the handler is not
    // asked to paint and the window stays dirty until one is back.
    for frame in 1..=3 {
        w.handler_mut().redraw = true;
        w.draw().unwrap();
        assert_eq!(w.handler().paints(), frame);
        done(&mut w);
    }
    assert_eq!(drain(&peer).1.len(), 3, "three pools");
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 3, "no buffer, no paint");
    assert!(w.client().frame_callback().is_none(), "nothing presented");
    w.handler_mut().redraw = false;
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 3);
    let buffer = w.client().buffers()[0].id();
    w.event(message(buffer, 0, &[])).unwrap();
    w.draw().unwrap();
    assert_eq!(
        w.handler().paints(),
        4,
        "still dirty, painted once a buffer is back"
    );
    assert!(w.client().frame_callback().is_some(), "presented");
    done(&mut w);
    w.draw().unwrap();
    assert_eq!(w.handler().paints(), 4, "clean again");
}

#[test]
fn the_title_follows_the_handler_after_a_paint() {
    let mut handler = Recorder::new();
    let (mut w, peer, _, _) = fixture(&mut handler);
    configure(&mut w, 83, 35);
    w.draw().unwrap();
    done(&mut w);
    drain(&peer);
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    assert!(
        !drain(&peer)
            .0
            .iter()
            .any(|m| m.object == TOPLEVEL && m.opcode == 2),
        "an unchanged title is not sent again"
    );
    done(&mut w);
    w.handler_mut().title = "Recorder (3)".into();
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    let (requests, _) = drain(&peer);
    let title = requests
        .iter()
        .position(|m| *m == text_request(TOPLEVEL, 2, "Recorder (3)"))
        .expect("the new title");
    let commit = requests
        .iter()
        .rposition(|m| m.object == SURFACE && m.opcode == 6)
        .expect("the frame's commit");
    assert!(title < commit, "the title goes out with the frame");
    // Three frames completed but never released hold every buffer busy:
    // a retitle is then sent on its own, no frame behind it, and the
    // frame that follows once a buffer is back does not send it again.
    done(&mut w);
    drain(&peer);
    w.handler_mut().title = "Recorder (4)".into();
    w.handler_mut().redraw = true;
    w.draw().unwrap();
    let (requests, _) = drain(&peer);
    assert_eq!(
        requests,
        [text_request(TOPLEVEL, 2, "Recorder (4)")],
        "the title alone, no frame"
    );
    let buffer = w.client().buffers()[0].id();
    w.event(message(buffer, 0, &[])).unwrap();
    w.draw().unwrap();
    let (requests, _) = drain(&peer);
    assert!(
        !requests
            .iter()
            .any(|m| m.object == TOPLEVEL && m.opcode == 2),
        "not sent again"
    );
    assert!(requests
        .iter()
        .any(|m| m.object == SURFACE && m.opcode == 6));
}

#[test]
fn a_copy_offers_the_text_at_the_press_and_its_send_crosses_the_right() {
    let mut handler = Recorder::new();
    handler.copy_on = Some(("a".into(), Arc::from("hello, clipboard")));
    let (mut w, peer, keyboard, pointer, device) = clipboard_fixture(&mut handler);
    w.tick(100).unwrap();
    focus_with_map(&mut w, &peer, keyboard);
    drain(&peer);
    press(&mut w, keyboard, 12, 30);
    assert_eq!(w.handler().outcomes, [Ok(())]);
    assert_eq!(w.handler().states.last(), Some(&(true, false, false)));
    // A source with both text MIMEs is the selection at the press's
    // serial.
    let (requests, _) = drain(&peer);
    let source = Cursor::new(&requests[0].payload).u32().unwrap();
    assert_eq!(
        requests,
        [
            message(requests[0].object, 0, &[source]),
            text_request(source, 0, UTF8),
            text_request(source, 0, PLAIN),
            message(device, 1, &[source, 12]),
        ]
    );
    // The send's right receives the text once an idle turn steps the
    // transfer, and the loop waits no longer than the transfer's pace
    // meanwhile; a turn with events still queued steps nothing.
    let (mut reader, writer) = endpoint();
    send_right(&mut w, &peer, source, PLAIN, &writer);
    drop(writer);
    w.end_turn(150, false).unwrap();
    assert_eq!(
        w.client().connection().wait(),
        Duration::from_millis(10),
        "sending: capped"
    );
    w.end_turn(200, true).unwrap();
    let mut text = String::new();
    reader.read_to_string(&mut text).unwrap();
    assert_eq!(text, "hello, clipboard");
    assert_eq!(w.client().connection().wait(), IDLE_WAIT, "sent: no cap");
    assert!(w.handler().notices.is_empty(), "{:?}", w.handler().notices);
    // A repeat has no serial to offer at, and neither has a paste; the
    // left button's press has one.
    release(&mut w, keyboard, 13, 30);
    press(&mut w, keyboard, 14, 30);
    w.end_turn(1000, true).unwrap();
    assert_eq!(last(&w), Some(&Record::Key("a".into(), true)));
    assert_eq!(
        w.handler().outcomes,
        [Ok(()), Ok(()), Err(Refusal::NoSerial)]
    );
    let (requests, _) = drain(&peer);
    let second = Cursor::new(&requests[0].payload).u32().unwrap();
    assert_eq!(
        requests.last(),
        Some(&message(source, 1, &[])),
        "the old source destroyed"
    );
    release(&mut w, keyboard, 15, 30);
    w.handler_mut().copy_on = Some(("press".into(), Arc::from("x".repeat(MAX_BYTES))));
    w.event(message(pointer, 0, &[16, SURFACE, fixed(20), fixed(20)]))
        .unwrap();
    drain(&peer);
    w.event(message(pointer, 3, &[17, 0, 0x110, 1])).unwrap();
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    let (requests, _) = drain(&peer);
    let big = Cursor::new(&requests[0].payload).u32().unwrap();
    assert!(requests.contains(&message(device, 1, &[big, 17])));
    assert_eq!(requests.last(), Some(&message(second, 1, &[])));
    // A text too long is refused before anything is offered; a copy
    // while the last is still being sent is refused too.
    w.event(message(pointer, 3, &[18, 0, 0x110, 0])).unwrap();
    w.handler_mut().copy_on = Some(("press".into(), Arc::from("x".repeat(MAX_BYTES + 1))));
    w.event(message(pointer, 3, &[19, 0, 0x110, 1])).unwrap();
    assert_eq!(w.handler().outcomes.last(), Some(&Err(Refusal::TooLong)));
    assert!(drain(&peer).0.is_empty());
    w.event(message(pointer, 3, &[20, 0, 0x110, 0])).unwrap();
    // A socket with a read timeout: a send that outlives its cancel
    // fails the read below rather than hanging it.
    let (mut pending, writer) = endpoint();
    send_right(&mut w, &peer, big, UTF8, &writer);
    drop(writer);
    w.end_turn(1300, true).unwrap();
    assert_eq!(
        w.client().connection().wait(),
        Duration::from_millis(10),
        "sending: capped"
    );
    w.handler_mut().copy_on = Some(("press".into(), Arc::from("short")));
    w.event(message(pointer, 3, &[21, 0, 0x110, 1])).unwrap();
    assert_eq!(w.handler().outcomes.last(), Some(&Err(Refusal::Sending)));
    w.event(message(pointer, 3, &[22, 0, 0x110, 0])).unwrap();
    // A second send while one is pending drops exactly its right.
    let (mut other, writer) = endpoint();
    send_right(&mut w, &peer, big, UTF8, &writer);
    drop(writer);
    assert_eq!(other.read(&mut [0]).unwrap(), 0, "dropped");
    // The device released with its manager cancels the send: its
    // endpoint closes short of the text, the wait is no longer capped,
    // a later send of the retired source drops its right, and the next
    // copy finds no device.
    w.event(message(REGISTRY, 1, &[5])).unwrap();
    assert!(!w.client().clipboard());
    let mut prefix = Vec::new();
    pending.read_to_end(&mut prefix).unwrap();
    assert!(prefix.len() < MAX_BYTES, "cancelled short of the text");
    w.end_turn(1400, true).unwrap();
    assert_eq!(w.client().connection().wait(), IDLE_WAIT);
    let (mut other, writer) = endpoint();
    send_right(&mut w, &peer, big, UTF8, &writer);
    drop(writer);
    assert_eq!(other.read(&mut [0]).unwrap(), 0, "retired: dropped");
    assert!(w.handler().notices.is_empty(), "{:?}", w.handler().notices);
    w.event(message(pointer, 3, &[23, 0, 0x110, 1])).unwrap();
    assert_eq!(w.handler().outcomes.last(), Some(&Err(Refusal::NoDevice)));
    assert_eq!(w.handler().states.last(), Some(&(false, false, false)));
}

#[test]
fn the_seat_going_cancels_the_send_and_the_focus_with_it() {
    let mut handler = Recorder::new();
    handler.copy_on = Some(("a".into(), Arc::from("x".repeat(MAX_BYTES))));
    let (mut w, peer, keyboard, _, _) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    drain(&peer);
    press(&mut w, keyboard, 12, 30);
    assert_eq!(w.handler().outcomes, [Ok(())]);
    let (requests, _) = drain(&peer);
    let source = Cursor::new(&requests[0].payload).u32().unwrap();
    let (mut pending, writer) = endpoint();
    send_right(&mut w, &peer, source, UTF8, &writer);
    drop(writer);
    w.end_turn(100, true).unwrap();
    assert_eq!(w.client().connection().wait(), Duration::from_millis(10));
    // The seat's removal releases the data device with it: the window's
    // half cancels the send, so the endpoint closes short of the text,
    // the wait is no longer capped, and the focus is lost.
    w.event(message(REGISTRY, 1, &[4])).unwrap();
    assert!(!w.client().clipboard());
    let mut prefix = Vec::new();
    pending.read_to_end(&mut prefix).unwrap();
    assert!(prefix.len() < MAX_BYTES, "cancelled short of the text");
    assert_eq!(last(&w), Some(&Record::Focus(false)));
    assert!(w.handler().notices.is_empty(), "{:?}", w.handler().notices);
    w.end_turn(200, true).unwrap();
    assert_eq!(w.client().connection().wait(), IDLE_WAIT);
}

#[test]
fn quitting_on_drag_cancellation_prevents_the_pending_key_list() {
    let mut handler = Recorder::new();
    handler.quit_on = Some(Record::CancelPointer);
    let (mut w, peer, keyboard, pointer) = fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    w.event(message(pointer, 0, &[16, SURFACE, fixed(20), fixed(20)]))
        .unwrap();
    w.event(message(pointer, 3, &[17, 0, 0x110, 1])).unwrap();
    press(&mut w, keyboard, 18, 59);
    assert_eq!(last(&w), Some(&Record::CancelPointer));
    assert!(w.client().closed());
    assert!(!w.help().is_open());
}

#[test]
fn opening_keys_does_not_lend_the_press_serial_to_drag_cancellation() {
    let mut handler = Recorder::new();
    let (mut w, peer, keyboard, pointer, _) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    w.event(message(pointer, 0, &[16, SURFACE, fixed(20), fixed(20)]))
        .unwrap();
    drain(&peer);
    w.handler_mut().copy_on = Some(("cancel".into(), Arc::from("cancelled")));
    w.handler_mut().show_keys = true;
    w.event(message(pointer, 3, &[17, 0, 0x110, 1])).unwrap();
    assert_eq!(last(&w), Some(&Record::CancelPointer));
    assert_eq!(w.handler().outcomes, [Err(Refusal::NoSerial)]);
    assert!(drain(&peer).0.is_empty());
}

#[test]
fn a_release_and_an_unfocused_window_have_no_clipboard_authority() {
    let mut handler = Recorder::new();
    handler.copy_on = Some(("press".into(), Arc::from("unfocused")));
    handler.paste_on = Some("press".into());
    let (mut w, peer, keyboard, pointer, device) = clipboard_fixture(&mut handler);
    selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
    drain(&peer);
    // The pointer is in but the keyboard is not: neither request has the
    // focus a selection follows.
    w.event(message(pointer, 0, &[16, SURFACE, fixed(20), fixed(20)]))
        .unwrap();
    w.event(message(pointer, 3, &[17, 0, 0x110, 1])).unwrap();
    assert_eq!(
        w.handler().outcomes,
        [Err(Refusal::NoFocus), Err(Refusal::NoFocus)]
    );
    w.event(message(pointer, 3, &[18, 0, 0x110, 0])).unwrap();
    assert!(drain(&peer).0.is_empty());
    // Focused, a copy asked at the button's release has no serial.
    focus_with_map(&mut w, &peer, keyboard);
    drain(&peer);
    w.handler_mut().copy_on = Some(("release".into(), Arc::from("released")));
    w.handler_mut().paste_on = None;
    w.event(message(pointer, 3, &[19, 0, 0x110, 1])).unwrap();
    w.event(message(pointer, 3, &[20, 0, 0x110, 0])).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::Pointer(
            PointerPhase::Release,
            20,
            20,
            false,
            false
        ))
    );
    assert_eq!(w.handler().outcomes.last(), Some(&Err(Refusal::NoSerial)));
    assert!(drain(&peer).0.is_empty());
}

#[test]
fn quitting_during_poll_or_paste_stops_the_turn_before_it_writes() {
    for quit_in_poll in [false, true] {
        let mut handler = Recorder::new();
        handler.copy_on = Some(("a".into(), Arc::from("unsent")));
        handler.paste_on = Some("v".into());
        let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut handler);
        w.tick(100).unwrap();
        focus_with_map(&mut w, &peer, keyboard);
        drain(&peer);
        press(&mut w, keyboard, 12, 30);
        release(&mut w, keyboard, 13, 30);
        let source = w.client().source().unwrap();
        drain(&peer);
        let (mut reader, writer) = endpoint();
        send_right(&mut w, &peer, source, UTF8, &writer);
        drop(writer);
        selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
        drain(&peer);
        press(&mut w, keyboard, 14, 47);
        let (_, files) = drain(&peer);
        let mut file = files.into_iter().next().unwrap();
        file.write_all(b"quit").unwrap();
        let paste = Record::Paste("quit".into());
        if quit_in_poll {
            w.handler_mut().quit_at_poll = Some(150);
            w.end_turn(150, true).unwrap();
            assert!(file.write_all(b"more").is_err(), "paste still open");
        } else {
            drop(file);
            w.handler_mut().quit_on = Some(paste.clone());
            w.end_turn(150, true).unwrap();
        }
        assert!(w.client().closed());
        assert_eq!(last(&w) == Some(&paste), !quit_in_poll);
        let mut written = Vec::new();
        reader.read_to_end(&mut written).unwrap();
        assert!(written.is_empty(), "{written:?}");
    }
}

#[test]
fn a_withdrawal_after_a_poll_or_an_input_takes_back_the_copy() {
    let secret: Arc<str> = Arc::from("x".repeat(MAX_BYTES));
    let mut handler = Recorder::new();
    handler.copy_on = Some(("a".into(), secret.clone()));
    let (mut w, peer, keyboard, _, _) = clipboard_fixture(&mut handler);
    w.tick(100).unwrap();
    focus_with_map(&mut w, &peer, keyboard);
    drain(&peer);
    // Nothing offered: a withdrawal destroys nothing.
    w.handler_mut().withdraw = true;
    w.end_turn(110, true).unwrap();
    assert!(drain(&peer).0.is_empty());
    press(&mut w, keyboard, 12, 30);
    release(&mut w, keyboard, 13, 30);
    let (requests, _) = drain(&peer);
    let source = Cursor::new(&requests[0].payload).u32().unwrap();
    // A send begun but not finished, its text far past one step.
    let (mut pending, writer) = endpoint();
    send_right(&mut w, &peer, source, UTF8, &writer);
    drop(writer);
    w.end_turn(150, true).unwrap();
    // Ours, the recorder's, the window's kept text and the send's.
    assert_eq!(Arc::strong_count(&secret), 4);
    // A poll's withdrawal cancels the send short of the text and
    // destroys the source, with no serial; the window keeps no copy of
    // the text, and the retired source drops a later send's right.
    w.handler_mut().withdraw = true;
    w.end_turn(160, false).unwrap();
    assert_eq!(drain(&peer).0, [message(source, 1, &[])]);
    assert_eq!(Arc::strong_count(&secret), 2);
    let mut prefix = Vec::new();
    pending.read_to_end(&mut prefix).unwrap();
    assert!(prefix.len() < MAX_BYTES, "cancelled short of the text");
    let (mut other, writer) = endpoint();
    send_right(&mut w, &peer, source, UTF8, &writer);
    drop(writer);
    assert_eq!(other.read(&mut [0]).unwrap(), 0, "retired: dropped");
    w.end_turn(170, true).unwrap();
    assert_eq!(w.client().connection().wait(), IDLE_WAIT, "nothing pending");
    // Asked during the input that copied, the window withdraws as soon
    // as the input is handled.
    w.handler_mut().copy_on = Some(("a".into(), Arc::from("short")));
    w.handler_mut().withdraw = true;
    press(&mut w, keyboard, 14, 30);
    let (requests, _) = drain(&peer);
    let second = Cursor::new(&requests[0].payload).u32().unwrap();
    assert_eq!(requests.last(), Some(&message(second, 1, &[])));
    assert!(w.client().source().is_none());
    release(&mut w, keyboard, 15, 30);
    // A short secret whose send is pending when an idle turn's poll
    // locks: withdrawn before that turn steps the send, so none of it
    // is written.
    w.handler_mut().copy_on = Some(("a".into(), Arc::from("hunter2")));
    press(&mut w, keyboard, 16, 30);
    release(&mut w, keyboard, 17, 30);
    let (requests, _) = drain(&peer);
    let third = Cursor::new(&requests[0].payload).u32().unwrap();
    let (mut short, writer) = endpoint();
    send_right(&mut w, &peer, third, UTF8, &writer);
    drop(writer);
    w.handler_mut().withdraw = true;
    w.end_turn(200, true).unwrap();
    let mut written = Vec::new();
    short.read_to_end(&mut written).unwrap();
    assert!(written.is_empty(), "{written:?}");
    assert_eq!(drain(&peer).0, [message(third, 1, &[])]);
    // Locking and quitting in one poll still withdraws before closing.
    press(&mut w, keyboard, 18, 30);
    let (requests, _) = drain(&peer);
    let fourth = Cursor::new(&requests[0].payload).u32().unwrap();
    w.handler_mut().withdraw = true;
    w.handler_mut().quit_at_poll = Some(0);
    w.end_turn(300, true).unwrap();
    assert!(w.client().closed());
    assert_eq!(drain(&peer).0, [message(fourth, 1, &[])]);
    // A closed window is not asked.
    w.handler_mut().withdraw = true;
    w.end_turn(310, true).unwrap();
    assert!(w.handler().withdraw);
    assert!(w.handler().notices.is_empty(), "{:?}", w.handler().notices);
}

#[test]
fn a_copy_or_a_close_request_drops_the_paste_in_flight_with_a_notice() {
    let mut handler = Recorder::new();
    handler.paste_on = Some("v".into());
    handler.copy_on = Some(("c".into(), Arc::from("replaced")));
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
    drain(&peer);
    press(&mut w, keyboard, 9, 47);
    assert_eq!(w.handler().outcomes, [Ok(())]);
    let (_, files) = drain(&peer);
    let mut file = files.into_iter().next().unwrap();
    file.write_all(b"stale").unwrap();
    // The copy replaces the selection the paste was asking: the notice
    // is the copy's, once, and the compositor's selection event that
    // follows finds no paste to cancel.
    release(&mut w, keyboard, 10, 47);
    press(&mut w, keyboard, 11, 46);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    assert_eq!(
        w.handler().notices,
        ["paste cancelled: a copy replaced the selection"]
    );
    assert_eq!(w.handler().states.last(), Some(&(true, true, true)));
    let (requests, _) = drain(&peer);
    let source = Cursor::new(&requests[0].payload).u32().unwrap();
    assert!(requests.contains(&message(device, 1, &[source, 11])));
    selection_offer(&mut w, device, 0xff00_0011, &[UTF8]);
    assert_eq!(w.handler().notices.len(), 1);
    drop(file);
    let seen = w.handler().inputs.len();
    w.end_turn(100, true).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    assert_eq!(w.client().connection().wait(), IDLE_WAIT);
    // A close request drops the paste too, before the handler hears it.
    release(&mut w, keyboard, 12, 46);
    press(&mut w, keyboard, 13, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    let (_, files) = drain(&peer);
    let mut file = files.into_iter().next().unwrap();
    file.write_all(b"late").unwrap();
    w.event(message(TOPLEVEL, 1, &[])).unwrap();
    assert_eq!(last(&w), Some(&Record::Close));
    assert_eq!(w.handler().states.last(), Some(&(true, true, false)));
    assert_eq!(w.handler().notices.len(), 2);
    assert_eq!(w.handler().notices[1], "paste cancelled: close requested");
    drop(file);
    let seen = w.handler().inputs.len();
    w.end_turn(200, true).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
}

#[test]
fn a_failed_clipboard_request_still_scrubs_the_frame_on_exit() {
    let mut handler = Recorder::new();
    handler.copy_on = Some(("a".into(), Arc::from("unsent")));
    let (mut w, peer, keyboard, _, _) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    configure(&mut w, 83, 35);
    drain(&peer);
    w.draw().unwrap();
    let (_, files) = drain(&peer);
    let mut bytes = vec![0; 83 * 35 * 4];
    files[0].read_exact_at(&mut bytes, 0).unwrap();
    assert!(bytes.iter().any(|&byte| byte != 0));
    w.handler_mut().withdraw = true;
    w.handler_mut().scrub = true;
    drop(peer);
    let outcome = w.event(message(keyboard, 3, &[12, 0, 30, 1]));
    assert!(outcome.unwrap_err().contains("Wayland write"));
    drop(w);
    files[0].read_exact_at(&mut bytes, 0).unwrap();
    assert!(bytes.iter().all(|&byte| byte == 0));
    assert!(!handler.scrub && !handler.withdraw);
}

#[test]
fn a_failed_receive_withdraws_locally_without_another_request() {
    let mut handler = Recorder::new();
    let text: Arc<str> = Arc::from("kept for sends");
    handler.copy_on = Some(("a".into(), text.clone()));
    handler.paste_on = Some("v".into());
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    press(&mut w, keyboard, 11, 30);
    let source = w.client().source().unwrap();
    selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
    drain(&peer);
    let owners = Arc::strong_count(&text);
    w.handler_mut().withdraw = true;
    drop(peer);
    let outcome = w.event(message(keyboard, 3, &[12, 0, 47, 1]));
    assert!(outcome.unwrap_err().contains("Wayland write"));
    assert_eq!(Arc::strong_count(&text) + 1, owners);
    assert_eq!(w.client().source(), Some(source));
}

#[test]
fn a_clipboard_request_the_connection_refuses_ends_the_loop() {
    let mut handler = Recorder::new();
    handler.copy_on = Some(("a".into(), Arc::from("unsent")));
    let (mut w, peer, keyboard, _, _) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    drain(&peer);
    // The compositor's end is gone: the source request fails at once,
    // the copy is refused as no device, and the input's turn ends the
    // loop with the write's error rather than the refusal.
    drop(peer);
    let outcome = w.event(message(keyboard, 3, &[12, 0, 30, 1]));
    assert!(
        outcome.as_ref().is_err_and(|e| e.contains("Wayland write")),
        "{outcome:?}"
    );
    assert_eq!(w.handler().outcomes, [Err(Refusal::NoDevice)]);
    assert_eq!(last(&w), Some(&Record::Key("a".into(), false)));
    // The same for a paste's receive request.
    let mut second = Recorder::new();
    second.paste_on = Some("v".into());
    drop(w);
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut second);
    focus_with_map(&mut w, &peer, keyboard);
    selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
    drain(&peer);
    drop(peer);
    let outcome = w.event(message(keyboard, 3, &[12, 0, 47, 1]));
    assert!(
        outcome.as_ref().is_err_and(|e| e.contains("Wayland write")),
        "{outcome:?}"
    );
    assert_eq!(w.handler().outcomes, [Err(Refusal::NoDevice)]);
}

#[test]
fn a_paste_asks_the_selection_and_its_text_arrives_as_an_input() {
    let mut handler = Recorder::new();
    handler.paste_on = Some("v".into());
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    // Nothing selected: refused. An offer without text: refused.
    press(&mut w, keyboard, 9, 47);
    assert_eq!(w.handler().outcomes, [Err(Refusal::NoSelection)]);
    selection_offer(&mut w, device, 0xff00_0010, &["image/png"]);
    release(&mut w, keyboard, 10, 47);
    press(&mut w, keyboard, 11, 47);
    assert_eq!(
        w.handler().outcomes.last(),
        Some(&Err(Refusal::NoSelection))
    );
    assert_eq!(w.handler().states.last(), Some(&(true, false, false)));
    // A text offer: the paste asks for it in the selection's preferred
    // spelling, and the text arrives whole at the end of a turn.
    selection_offer(
        &mut w,
        device,
        0xff00_0011,
        &[PLAIN, "text/plain;charset=utf-8"],
    );
    drain(&peer);
    release(&mut w, keyboard, 12, 47);
    press(&mut w, keyboard, 13, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    let (requests, files) = drain(&peer);
    assert_eq!(
        requests,
        [text_request(0xff00_0011, 1, "text/plain;charset=utf-8")]
    );
    // A second paste while one is arriving is refused; the loop waits
    // no longer than the transfer's pace.
    release(&mut w, keyboard, 14, 47);
    press(&mut w, keyboard, 15, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Err(Refusal::Pasting)));
    assert_eq!(w.handler().states.last(), Some(&(true, true, true)));
    w.end_turn(100, false).unwrap();
    assert_eq!(w.client().connection().wait(), Duration::from_millis(10));
    let mut file = files.into_iter().next().unwrap();
    file.write_all("pasted \u{e9}".as_bytes()).unwrap();
    drop(file);
    // A turn with events still queued admits nothing, so a cancellation
    // behind them is seen first; the idle turn delivers the text.
    let seen = w.handler().inputs.len();
    w.end_turn(150, false).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    w.end_turn(200, true).unwrap();
    assert_eq!(w.handler().inputs.len(), seen + 1);
    assert_eq!(last(&w), Some(&Record::Paste("pasted \u{e9}".into())));
    assert_eq!(w.handler().states.last(), Some(&(true, true, false)));
    assert_eq!(w.client().connection().wait(), IDLE_WAIT);
    assert!(w.handler().notices.is_empty(), "{:?}", w.handler().notices);
    // A paste cancelled by the selection changing, by focus lost and by
    // the device going is a notice, and never a text.
    release(&mut w, keyboard, 16, 47);
    press(&mut w, keyboard, 17, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    let (_, files) = drain(&peer);
    let mut file = files.into_iter().next().unwrap();
    file.write_all(b"stale").unwrap();
    selection_offer(&mut w, device, 0xff00_0012, &[UTF8]);
    assert_eq!(
        w.handler().notices,
        ["paste cancelled: the selection changed"]
    );
    drop(file);
    let seen = w.handler().inputs.len();
    w.end_turn(300, true).unwrap();
    assert_eq!(w.handler().inputs.len(), seen);
    release(&mut w, keyboard, 18, 47);
    press(&mut w, keyboard, 19, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    drain(&peer);
    w.event(message(keyboard, 2, &[20, SURFACE])).unwrap();
    assert_eq!(w.handler().notices.len(), 2);
    assert_eq!(w.handler().notices[1], "paste cancelled: focus lost");
    assert_eq!(last(&w), Some(&Record::Focus(false)));
    // The selection followed the focus out: a refocus needs a new offer
    // before a paste can ask.
    w.event(message(keyboard, 1, &[21, SURFACE, 0])).unwrap();
    w.event(message(keyboard, 4, &[22, 0, 0, 0, 0])).unwrap();
    press(&mut w, keyboard, 23, 47);
    assert_eq!(
        w.handler().outcomes.last(),
        Some(&Err(Refusal::NoSelection))
    );
    selection_offer(&mut w, device, 0xff00_0013, &[UTF8]);
    release(&mut w, keyboard, 24, 47);
    press(&mut w, keyboard, 25, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    drain(&peer);
    w.event(message(REGISTRY, 1, &[5])).unwrap();
    assert_eq!(w.handler().notices.len(), 3);
    assert_eq!(
        w.handler().notices[2],
        "paste cancelled: the clipboard went away"
    );
    // A paste that stalls past its deadline is a notice too.
    let mut second = Recorder::new();
    second.paste_on = Some("v".into());
    drop(w);
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut second);
    focus_with_map(&mut w, &peer, keyboard);
    selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
    drain(&peer);
    w.tick(1000).unwrap();
    press(&mut w, keyboard, 9, 47);
    assert_eq!(w.handler().outcomes, [Ok(())]);
    let (_, files) = drain(&peer);
    let _held = files.into_iter().next().unwrap();
    w.end_turn(5999, false).unwrap();
    assert!(w.handler().notices.is_empty());
    w.end_turn(6000, false).unwrap();
    assert_eq!(
        w.handler().notices,
        ["paste failed: clipboard read deadline"]
    );
    assert!(!w
        .handler()
        .inputs
        .iter()
        .any(|r| matches!(r, Record::Paste(_))));
}

#[test]
fn a_picture_paste_asks_for_png_and_its_bytes_arrive_whole() {
    let mut handler = Recorder::new();
    handler.image_on = Some("v".into());
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    // Nothing selected, and a selection of text only: no picture.
    press(&mut w, keyboard, 9, 47);
    assert_eq!(w.handler().outcomes, [Err(Refusal::NoImage)]);
    selection_offer(&mut w, device, 0xff00_0010, &[UTF8]);
    release(&mut w, keyboard, 10, 47);
    press(&mut w, keyboard, 11, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Err(Refusal::NoImage)));
    assert_eq!(w.handler().images, [false, false]);
    // Text, a JPEG and a PNG: the PNG is asked for.
    selection_offer(
        &mut w,
        device,
        0xff00_0011,
        &[UTF8, "IMAGE/JPEG", PNG, "image/gif"],
    );
    drain(&peer);
    release(&mut w, keyboard, 12, 47);
    press(&mut w, keyboard, 13, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    assert_eq!(w.handler().images.last(), Some(&true));
    let (requests, files) = drain(&peer);
    assert_eq!(requests, [text_request(0xff00_0011, 1, PNG)]);
    // Bytes that are not text, past text's budget, arrive as they were
    // sent.
    let mut sent = vec![0x89, b'P', b'N', b'G', 0xff, 0, 0xfe];
    sent.extend((0..MAX_BYTES + 1).map(|i| i as u8));
    let mut file = files.into_iter().next().unwrap();
    let bytes = sent.clone();
    let writer = std::thread::spawn(move || file.write_all(&bytes).unwrap());
    let now = 100;
    settle(&mut w, now, |w| {
        matches!(last(w), Some(Record::PasteImage(..)))
    });
    assert!(
        last(&w) == Some(&Record::PasteImage(PNG.into(), sent)),
        "the picture arrives whole"
    );
    writer.join().unwrap();
    assert!(w.handler().notices.is_empty(), "{:?}", w.handler().notices);
    // A text paste after it is text again.
    w.handler_mut().image_on = None;
    w.handler_mut().paste_on = Some("v".into());
    release(&mut w, keyboard, 14, 47);
    press(&mut w, keyboard, 15, 47);
    let (requests, files) = drain(&peer);
    assert_eq!(requests, [text_request(0xff00_0011, 1, UTF8)]);
    let mut file = files.into_iter().next().unwrap();
    file.write_all(b"words").unwrap();
    drop(file);
    w.end_turn(now + 1, true).unwrap();
    assert_eq!(last(&w), Some(&Record::Paste("words".into())));
    // A JPEG alone is asked for, and delivered, as it was spelled.
    w.handler_mut().paste_on = None;
    w.handler_mut().image_on = Some("v".into());
    selection_offer(&mut w, device, 0xff00_0012, &["IMAGE/JPEG"]);
    drain(&peer);
    release(&mut w, keyboard, 16, 47);
    press(&mut w, keyboard, 17, 47);
    let (requests, files) = drain(&peer);
    assert_eq!(requests, [text_request(0xff00_0012, 1, "IMAGE/JPEG")]);
    let mut file = files.into_iter().next().unwrap();
    file.write_all(&[0xff, 0xd8, 0xff, 0xd9]).unwrap();
    drop(file);
    w.end_turn(now + 2, true).unwrap();
    assert_eq!(
        last(&w),
        Some(&Record::PasteImage(
            "IMAGE/JPEG".into(),
            vec![0xff, 0xd8, 0xff, 0xd9]
        ))
    );
    // A picture paste cancelled by focus lost leaves nothing behind: the
    // text paste after the refocus is text.
    release(&mut w, keyboard, 18, 47);
    press(&mut w, keyboard, 19, 47);
    assert_eq!(w.handler().outcomes.last(), Some(&Ok(())));
    drain(&peer);
    w.event(message(keyboard, 2, &[20, SURFACE])).unwrap();
    assert_eq!(
        w.handler().notices.last().map(String::as_str),
        Some("paste cancelled: focus lost")
    );
    w.event(message(keyboard, 1, &[21, SURFACE, 0])).unwrap();
    w.event(message(keyboard, 4, &[22, 0, 0, 0, 0])).unwrap();
    selection_offer(&mut w, device, 0xff00_0013, &[UTF8, PNG]);
    drain(&peer);
    w.handler_mut().image_on = None;
    w.handler_mut().paste_on = Some("v".into());
    press(&mut w, keyboard, 23, 47);
    let (requests, files) = drain(&peer);
    assert_eq!(requests, [text_request(0xff00_0013, 1, UTF8)]);
    let mut file = files.into_iter().next().unwrap();
    file.write_all(b"after").unwrap();
    drop(file);
    w.end_turn(now + 3, true).unwrap();
    assert_eq!(last(&w), Some(&Record::Paste("after".into())));
}

/// Ends idle turns at `now`, the clock held below every deadline, with a
/// real pause between them so a writer thread makes progress, until
/// `done` or ten seconds pass.
fn settle(w: &mut Window<'_, Recorder>, now: u64, done: impl Fn(&Window<'_, Recorder>) -> bool) {
    let start = std::time::Instant::now();
    while !done(w) && start.elapsed() < Duration::from_secs(10) {
        w.end_turn(now, true).unwrap();
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn a_picture_paste_past_its_budget_fails_with_a_notice() {
    let mut handler = Recorder::new();
    handler.image_on = Some("v".into());
    let (mut w, peer, keyboard, _, device) = clipboard_fixture(&mut handler);
    focus_with_map(&mut w, &peer, keyboard);
    selection_offer(&mut w, device, 0xff00_0010, &[PNG]);
    drain(&peer);
    press(&mut w, keyboard, 9, 47);
    assert_eq!(w.handler().outcomes, [Ok(())]);
    let (_, files) = drain(&peer);
    let mut file = files.into_iter().next().unwrap();
    // A picture's own budget bounds it.
    let writer = std::thread::spawn(move || {
        let chunk = vec![0u8; 1 << 20];
        let mut left = MAX_IMAGE_BYTES + 1;
        while left > 0 {
            let n = left.min(chunk.len());
            if file.write_all(&chunk[..n]).is_err() {
                return;
            }
            left -= n;
        }
    });
    settle(&mut w, 100, |w| !w.handler().notices.is_empty());
    assert_eq!(
        w.handler().notices,
        ["paste failed: the clipboard holds more than a paste takes"]
    );
    assert!(!w
        .handler()
        .inputs
        .iter()
        .any(|r| matches!(r, Record::PasteImage(..))));
    drop(w);
    writer.join().unwrap();
}

/// A typeface whose '0' is a square of half the em on the baseline.
fn typeface() -> Typeface {
    let square = vec![
        (0, 0, true),
        (0, 500, true),
        (500, 500, true),
        (500, 0, true),
    ];
    let mut builder = fonts::Builder::new(vec![
        fonts::Glyph::Empty,
        fonts::Glyph::Simple(vec![square]),
    ]);
    builder.format4 = vec![fonts::Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30))];
    Typeface::new(builder.font(), None).unwrap()
}

/// The frame a window presents for the corner composition, through
/// `typeface` when given one.
fn presented(typeface: Option<Typeface>) -> Vec<u8> {
    let mut handler = Recorder::new();
    let (mut w, peer, _, _) = fixture(&mut handler);
    if let Some(typeface) = typeface {
        w = w.with_typeface(typeface);
    }
    configure(&mut w, 83, 35);
    drain(&peer);
    w.draw().unwrap();
    let (_, files) = drain(&peer);
    let mut bytes = vec![0; 83 * 35 * 4];
    files[0].read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

#[test]
fn a_window_given_a_typeface_executes_glyphs_through_its_fitted_face() {
    let font = td_ui::font::pinned().unwrap();
    let surface = Surface::new(83, 35, Scale::default()).unwrap();
    let direct = |typeface: Option<&mut Typeface>| {
        let mut pixels = vec![0; 83 * 35 * 4];
        {
            let mut raster = Raster::new(&mut pixels, &font, surface, 83 * 4).unwrap();
            if let Some(face) = typeface.and_then(|t| t.face(surface.scale)) {
                raster = raster.with_face(face);
            }
            raster.paint(&Corner(surface), surface.bounds()).unwrap();
        }
        pixels
    };
    let outline = presented(Some(typeface()));
    let bitmap = presented(None);
    assert_eq!(outline, direct(Some(&mut typeface())));
    assert_eq!(bitmap, direct(None));
    assert_ne!(outline, bitmap, "the glyph's cell differs");
}

/// Prose faces whose 'm' is 700 units wide and 500 tall, and '0' a square.
fn prose_faces() -> Faces {
    let rectangle = |right: i32| {
        vec![
            (0, 0, true),
            (0, 500, true),
            (right, 500, true),
            (right, 0, true),
        ]
    };
    let mut builder = fonts::Builder::new(vec![
        fonts::Glyph::Empty,
        fonts::Glyph::Simple(vec![rectangle(500)]),
        fonts::Glyph::Simple(vec![rectangle(700)]),
    ]);
    builder.format4 = vec![
        fonts::Segment::Delta(0x30, 0x30, 1u16.wrapping_sub(0x30)),
        fonts::Segment::Delta(0x6d, 0x6d, 2u16.wrapping_sub(0x6d)),
    ];
    let bytes = builder.font();
    let four = || [bytes.clone(), bytes.clone(), bytes.clone(), bytes.clone()];
    Faces::new(four(), four()).unwrap()
}

/// The frame a window presents for the corner composition and a prose
/// glyph, from `prose` when given.
fn presented_prose(prose: Option<Faces>) -> Vec<u8> {
    let mut handler = Recorder::new();
    handler.prose = true;
    let (mut w, peer, _, _) = fixture(&mut handler);
    if let Some(prose) = prose {
        w = w.with_prose(prose);
    }
    configure(&mut w, 83, 35);
    drain(&peer);
    w.draw().unwrap();
    let (_, files) = drain(&peer);
    let mut bytes = vec![0; 83 * 35 * 4];
    files[0].read_exact_at(&mut bytes, 0).unwrap();
    bytes
}

#[test]
fn a_window_given_prose_faces_draws_prose_glyphs_through_them() {
    let font = td_ui::font::pinned().unwrap();
    let surface = Surface::new(83, 35, Scale::default()).unwrap();
    let direct = |prose: Option<&mut Faces>| {
        let mut pixels = vec![0; 83 * 35 * 4];
        {
            let mut raster = Raster::new(&mut pixels, &font, surface, 83 * 4)
                .unwrap()
                .with_prose(prose);
            raster.paint(&Corner(surface), surface.bounds()).unwrap();
            raster.draw(prose_glyph(surface));
        }
        pixels
    };
    let proportional = presented_prose(Some(prose_faces()));
    let cell = presented_prose(None);
    assert_eq!(proportional, direct(Some(&mut prose_faces())));
    assert_eq!(cell, direct(None));
    assert_ne!(proportional, cell, "the glyph's face differs");
}

#[test]
fn owned_clipboard_lifetime_survives_cancel_and_releases_on_delivery_or_withdrawal() {
    use td_alloc::Budget;
    use td_ui::clipboard::OwnedText;
    for withdraw in [false, true] {
        let root = Budget::new(4 * MAX_BYTES).unwrap();
        let empty = root.used();
        let mut handler = Recorder::new();
        let source_text = "owned é clipboard".repeat(20);
        handler.owned_copy = Some(OwnedText::copy(&root, &source_text).unwrap());
        let held = root.used();
        let (mut w, peer, keyboard, _, _) = clipboard_fixture(&mut handler);
        focus_with_map(&mut w, &peer, keyboard);
        drain(&peer);
        press(&mut w, keyboard, 12, 30);
        assert_eq!(w.handler().outcomes, [Ok(())]);
        assert_eq!(root.used(), held);
        let (requests, _) = drain(&peer);
        let source = Cursor::new(&requests[0].payload).u32().unwrap();
        let (mut reader, writer) = endpoint();
        send_right(&mut w, &peer, source, UTF8, &writer);
        drop(writer);
        // Source cancellation drops the board owner; a queued send retains it.
        w.event(message(source, 2, &[])).unwrap();
        assert_eq!(root.used(), held);
        if withdraw {
            w.handler_mut().withdraw = true;
        }
        w.end_turn(100, true).unwrap();
        let mut received = String::new();
        reader.read_to_string(&mut received).unwrap();
        assert_eq!(received, if withdraw { "" } else { &source_text });
        assert_eq!(root.used(), empty);
    }
}
