//! The driven UI's semantic seam: the half a consumer implements once so an
//! agent or a test can operate it without a protocol of its own. A consumer
//! gives a `Controller` over its own closed action type, a table of
//! `Binding`s naming those actions, its `state` body and its current
//! `Composition`; the toolkit routes the generic verbs (`state`, `actions`,
//! `action`, `key`, `held`, `pointer`, `wheel`, `resize`, `focus`, `tick`,
//! `text`, `frame`, `frame-page`) over `control`'s envelope, reads text
//! back from the draw stream and paints the frame for inspection. Whether
//! a verb reads or acts stays the consumer's: the router borrows for the
//! reading verbs and passes acting ones through the consumer's own
//! dispatch.

use crate::control::{
    self, decimal, envelope, size, unhex_into, Envelope, ErrorCode, Parse, Refusal,
};
use crate::font::Font;
use crate::keyboard::Held;
use crate::raster::{self, Composition, Scale, Surface};
use std::sync::OnceLock;
use td_draw::readback::{Grid, Text};
use td_draw::XrgbBuffer;

/// A key chord on the wire: bytes after hex decoding.
pub const KEY_BYTES: usize = 32;
/// Fields after the verb in one request.
pub const ARGUMENTS: usize = 8;
/// Frame bytes in one `frame-page` reply, hex-encoded to half a frame.
pub const PAGE_BYTES: usize = 256 * 1024;
/// Wheel deltas in whole rows or columns per request.
pub const WHEEL_LIMIT: i32 = 16_777_216;
/// The generic verbs. One of these with fields it does not take is
/// `protocol` at the router; only other names reach a consumer's
/// `request`.
pub const VERBS: &[&str] = &[
    "state",
    "actions",
    "action",
    "key",
    "held",
    "pointer",
    "wheel",
    "resize",
    "focus",
    "tick",
    "text",
    "frame",
    "frame-page",
];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PointerPhase {
    Press,
    Move,
    Release,
}

/// One semantic input, as the keyboard, pointer, compositor or clock would
/// deliver it; the consumer's own key table turns a chord into an action.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Input<'a> {
    Key {
        chord: &'a str,
    },
    /// The modifiers held changed, with no key under them; the keyboard
    /// reports it once per change (`client::KeyboardEvent::Held`), and on
    /// the wire `held` names them as a chord prefix (`C-M-S-`, `-` for
    /// none).
    Held(Held),
    Pointer {
        phase: PointerPhase,
        x: u32,
        y: u32,
    },
    Wheel {
        rows: i32,
        columns: i32,
    },
    Resize {
        width: usize,
        height: usize,
        scale: u8,
    },
    Focus(bool),
    Tick(u64),
}

/// What a dispatch did, as the reply words it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Outcome {
    Changed,
    Ignored,
    Quit,
}

impl Outcome {
    pub fn word(self) -> &'static str {
        match self {
            Self::Changed => "changed",
            Self::Ignored => "ignored",
            Self::Quit => "quit",
        }
    }
}

/// One row of a consumer's action table: the name `action` takes, the
/// chord its keyboard binds by default, the argument shape and the help
/// line, so an agent reads the table instead of guessing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Binding {
    pub name: &'static str,
    pub chord: Option<&'static str>,
    pub arguments: &'static str,
    pub help: &'static str,
}

/// A consumer's driven surface. The reading verbs borrow; `action` and
/// `input` are the consumer's own admission, the same its keyboard uses.
pub trait Controller {
    type Error: ErrorCode + From<control::Error>;
    /// The closed action table; `check` holds it to the grammar.
    fn bindings(&self) -> &'static [Binding];
    /// Admission for reply storage independent of scene composition.
    fn reply_reservations(&self) -> &dyn td_alloc::Reservations {
        static DEFAULT: td_alloc::Alloc = td_alloc::Alloc::UNLIMITED;
        &DEFAULT
    }
    /// Apply one named action with the fields the request carried.
    fn action(&mut self, name: &str, arguments: &[&str]) -> Result<Outcome, Self::Error>;
    /// Deliver one input through the consumer's own key and pointer paths.
    fn input(&mut self, input: Input<'_>) -> Result<Outcome, Self::Error>;
    /// The body of `state`: the consumer's tab-separated facts.
    fn state(&self) -> Result<String, Self::Error>;
    /// One reading of what the window shows now, for `text`, `frame` and
    /// `frame-page`: `view` runs once over the composition. A consumer
    /// whose scene borrows its model builds the scene here, per request,
    /// and may fail with its own error.
    fn compose<R>(&self, view: impl FnOnce(&dyn Composition) -> R) -> Result<R, Self::Error>;
    /// Supplies the reservation allowance for text readback and frame pixel storage.
    fn compose_with_reservations<R>(
        &self,
        view: impl FnOnce(&dyn td_alloc::Reservations, &dyn Composition) -> R,
    ) -> Result<R, Self::Error> {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.compose(|scene| view(&admission, scene))
    }
    /// A verb outside the generic set; unknown verbs are `protocol`.
    fn request(&mut self, name: &str, arguments: &[&str]) -> Result<String, Self::Error> {
        let _ = (name, arguments);
        Err(control::Error::Protocol.into())
    }
}

/// The table's grammar, held once in a consumer's tests: names in the code
/// grammar and unique, chords unique and within the key bound, argument
/// shapes and help lines printable ASCII without tabs, help present.
pub fn check(bindings: &[Binding]) -> Result<(), String> {
    for (index, binding) in bindings.iter().enumerate() {
        if !control::valid_code(binding.name) {
            return Err(format!(
                "action name `{}` is outside the code grammar",
                binding.name
            ));
        }
        if binding.help.is_empty() {
            return Err(format!("action `{}` has no help line", binding.name));
        }
        for (what, text) in [("arguments", binding.arguments), ("help", binding.help)] {
            if !text.bytes().all(|b| (b' '..=b'~').contains(&b)) {
                return Err(format!(
                    "action `{}` {what} is not printable ASCII",
                    binding.name
                ));
            }
        }
        if let Some(chord) = binding.chord {
            if chord.is_empty() || chord.len() > KEY_BYTES || chord.chars().any(char::is_control) {
                return Err(format!(
                    "action `{}` chord `{chord}` is outside the key bound",
                    binding.name
                ));
            }
        }
        for earlier in bindings.get(..index).unwrap_or(&[]) {
            if earlier.name == binding.name {
                return Err(format!("action name `{}` is bound twice", binding.name));
            }
            if binding.chord.is_some() && earlier.chord == binding.chord {
                return Err(format!(
                    "chord `{}` binds both `{}` and `{}`",
                    binding.chord.unwrap_or(""),
                    earlier.name,
                    binding.name
                ));
            }
        }
    }
    Ok(())
}

/// The action a chord is bound to, if any.
pub fn bound<'a>(bindings: &'a [Binding], chord: &str) -> Option<&'a Binding> {
    bindings.iter().find(|binding| binding.chord == Some(chord))
}

/// The table as `--help actions` prints it: one aligned row per action.
pub fn help(bindings: &[Binding]) -> String {
    let name_width = bindings.iter().map(|b| b.name.len()).max().unwrap_or(0);
    let chord_width = bindings
        .iter()
        .map(|b| b.chord.unwrap_or("-").chars().count())
        .max()
        .unwrap_or(0);
    let argument_width = bindings
        .iter()
        .map(|b| {
            if b.arguments.is_empty() {
                1
            } else {
                b.arguments.len()
            }
        })
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for binding in bindings {
        let arguments = if binding.arguments.is_empty() {
            "-"
        } else {
            binding.arguments
        };
        out.push_str(&format!(
            "{:name_width$}  {:chord_width$}  {:argument_width$}  {}\n",
            binding.name,
            binding.chord.unwrap_or("-"),
            arguments,
            binding.help
        ));
    }
    out
}

/// One request over the generic verbs, answered as `control` frames it.
/// A consumer's replay and socket both hand their payloads here.
pub fn request<C: Controller>(controller: &mut C, input: &[u8]) -> String {
    let mut out = String::new();
    request_into(controller, input, &mut out);
    out
}

/// Replace the previous reply, reusing its storage even for refusals.
pub fn request_into<C: Controller>(controller: &mut C, input: &[u8], out: &mut String) {
    out.clear();
    let result = envelope::<C::Error>(input).and_then(|line| {
        let id = line.id;
        dispatch(controller, line, out).map_err(|error| Refusal { id, error })
    });
    if let Err(refusal) = result {
        *out = refusal.response_in(core::mem::take(out));
    }
}

/// A request as the bounded worker hands it to a consumer's turn. The
/// envelope and the field count are judged on the worker's thread, so a
/// malformed frame is refused there without the consumer, as the
/// transport promises; the bytes reach the turn, where `request` judges
/// the verb and its fields against the consumer. `Worker<Payload>` is the
/// socket wiring of a driven consumer.
pub struct Payload {
    bytes: Vec<u8>,
}

impl Payload {
    /// The validated request line, for `request`.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn validate(payload: &[u8]) -> Result<u64, Refusal<control::Error>> {
        let line = envelope::<control::Error>(payload)?;
        let id = line.id;
        line.arguments_into(&mut [""; ARGUMENTS])
            .map_err(|error| Refusal { id, error })?;
        Ok(id)
    }
}

impl Parse for Payload {
    type Error = control::Error;

    fn parse(payload: &[u8]) -> Result<Self, Refusal<control::Error>> {
        let id = Self::validate(payload)?;
        let admission = td_alloc::Alloc::UNLIMITED;
        let bytes = td_alloc::copy_vec(&admission, payload).map_err(|_| Refusal {
            id,
            error: control::Error::Limit,
        })?;
        Ok(Self { bytes })
    }

    fn parse_owned(bytes: Vec<u8>) -> Result<Self, Refusal<control::Error>> {
        Self::validate(&bytes)?;
        Ok(Self { bytes })
    }
}

fn dispatch<C: Controller>(
    controller: &mut C,
    line: Envelope<'_>,
    out: &mut String,
) -> Result<(), C::Error> {
    use control::Error::Protocol;
    let (id, name) = (line.id, line.name);
    let mut fields = [""; ARGUMENTS];
    let arguments = line.arguments_into(&mut fields)?;
    enum Command<'a> {
        Action(&'a str, &'a [&'a str]),
        Input(Input<'a>),
    }
    let mut storage = [0; KEY_BYTES];
    let command = match (name, arguments) {
        ("state", []) => {
            let body = controller.state()?;
            return Ok(control::append_ok(
                controller.reply_reservations(),
                out,
                id,
                &body,
            )?);
        }
        ("actions", []) => {
            return Ok(actions(
                controller.reply_reservations(),
                id,
                controller.bindings(),
                out,
            )?);
        }
        ("action", [action, rest @ ..]) => {
            if !controller.bindings().iter().any(|b| b.name == *action) {
                return Err(Protocol.into());
            }
            Command::Action(action, rest)
        }
        ("key", [chord]) => {
            let chord =
                core::str::from_utf8(unhex_into(chord, &mut storage)?).map_err(|_| Protocol)?;
            if chord.is_empty() || chord.chars().any(char::is_control) {
                return Err(Protocol.into());
            }
            Command::Input(Input::Key { chord })
        }
        ("held", [held]) => Command::Input(Input::Held(Held::parse(held).ok_or(Protocol)?)),
        ("pointer", [phase, x, y]) => {
            let phase = match *phase {
                "press" => PointerPhase::Press,
                "move" => PointerPhase::Move,
                "release" => PointerPhase::Release,
                _ => return Err(Protocol.into()),
            };
            let x = u32::try_from(decimal(x)?).map_err(|_| Protocol)?;
            let y = u32::try_from(decimal(y)?).map_err(|_| Protocol)?;
            Command::Input(Input::Pointer { phase, x, y })
        }
        ("wheel", [rows, columns]) => Command::Input(Input::Wheel {
            rows: td_encoding::control::signed(rows, WHEEL_LIMIT)?,
            columns: td_encoding::control::signed(columns, WHEEL_LIMIT)?,
        }),
        ("resize", [width, height, scale]) => {
            let width = size(width)?;
            let height = size(height)?;
            let scale = u8::try_from(decimal(scale)?).map_err(|_| Protocol)?;
            // The raster's ceilings, before the consumer lays anything out.
            Surface::new(width, height, Scale::new(scale).map_err(wire)?).map_err(wire)?;
            Command::Input(Input::Resize {
                width,
                height,
                scale,
            })
        }
        ("focus", [focused]) => Command::Input(Input::Focus(control::boolean(focused)?)),
        ("tick", [now]) => Command::Input(Input::Tick(decimal(now)?)),
        ("text", []) => {
            return controller
                .compose_with_reservations(|admission, scene| {
                    text_reply(admission, scene, id, out)
                })?
                .map_err(Into::into);
        }
        ("frame", []) => {
            return controller
                .compose_with_reservations(|admission, scene| {
                    let frame = paint_in(admission, scene).map_err(wire)?;
                    // Four decimal fields, status, separators and the 16-digit digest.
                    let mut scratch = [0; 128];
                    let line = control::ok_into(
                        id,
                        format_args!(
                            "{}\t{}\t{}\t{:016x}",
                            frame.surface.width,
                            frame.surface.height,
                            frame.surface.scale.value(),
                            fnv1a64(&frame.rgb)
                        ),
                        &mut scratch,
                    )?;
                    td_alloc::push_str_in(admission, out, line).map_err(|_| control::Error::Limit)
                })?
                .map_err(Into::into);
        }
        ("frame-page", [offset, limit]) => {
            let offset = size(offset)?;
            let limit = size(limit)?;
            if limit == 0 {
                return Err(Protocol.into());
            }
            if limit > PAGE_BYTES {
                return Err(control::Error::Limit.into());
            }
            return controller
                .compose_with_reservations(|admission, scene| {
                    let frame = paint_in(admission, scene).map_err(wire)?;
                    let end = offset.saturating_add(limit).min(frame.rgb.len());
                    let page = frame.rgb.get(offset..end).ok_or(Protocol)?;
                    hex_reply(
                        admission,
                        out,
                        id,
                        format_args!(
                            "{}\t{}\t{offset}",
                            frame.surface.width, frame.surface.height
                        ),
                        page.len(),
                        |field| td_encoding::hex_into(page, field),
                    )
                })?
                .map_err(Into::into);
        }
        (verb, _) if VERBS.contains(&verb) => return Err(Protocol.into()),
        _ => {
            // Custom verbs own their effects and may already have committed.
            let body = controller.request(name, arguments)?;
            let admission = td_alloc::Alloc::UNLIMITED;
            if control::append_ok(&admission, out, id, &body).is_err() {
                out.clear();
            }
            return Ok(());
        }
    };
    // Reserve for any outcome before the consumer can change state.
    let longest = [Outcome::Changed, Outcome::Ignored, Outcome::Quit]
        .into_iter()
        .map(|o| o.word().len())
        .max()
        .unwrap_or(0);
    let capacity = td_encoding::control::success_len(id, longest)?;
    td_alloc::reserve_string_in(controller.reply_reservations(), out, capacity)
        .map_err(|_| control::Error::Limit)?;
    let outcome = match command {
        Command::Action(action, rest) => controller.action(action, rest)?,
        Command::Input(input) => controller.input(input)?,
    };
    Ok(control::append_ok(
        controller.reply_reservations(),
        out,
        id,
        outcome.word(),
    )?)
}

/// Build a success line with a final hex field in one admitted allocation.
fn hex_reply(
    admission: &dyn td_alloc::Reservations,
    out: &mut String,
    id: u64,
    fields: core::fmt::Arguments<'_>,
    byte_count: usize,
    encode: impl FnOnce(&mut [u8]) -> Option<usize>,
) -> control::Result<()> {
    use control::Error::Limit;
    // The ID and at most three usize fields, separators included.
    let mut scratch = [0; b"1\t\tok\t\t\t\t".len()
        + (u64::MAX.ilog10() as usize + 1)
        + 3 * (usize::MAX.ilog10() as usize + 1)];
    let prefix = control::ok_into(id, format_args!("{fields}\t"), &mut scratch)?;
    let encoded = byte_count.checked_mul(2).ok_or(Limit)?.max(1);
    let length = prefix.len().checked_add(encoded).ok_or(Limit)?;
    td_alloc::reserve_string_in(admission, out, length).map_err(|_| Limit)?;
    let mut reply = core::mem::take(out).into_bytes();
    td_alloc::resize_in(admission, &mut reply, length, 0).map_err(|_| Limit)?;
    let (header, field) = reply.split_at_mut_checked(prefix.len()).ok_or(Limit)?;
    header.copy_from_slice(prefix.as_bytes());
    if byte_count == 0 {
        field.fill(b'-');
    } else if encode(field) != Some(encoded) {
        return Err(Limit);
    }
    *out = String::from_utf8(reply).map_err(|_| control::Error::Protocol)?;
    Ok(())
}

/// `N` then, per action, its name and, each in hex with `-` for none, its
/// chord, argument shape and help line. Hex keeps a literal `-` chord
/// apart from absence and whatever a table holds off the ASCII line;
/// `check` is the consumer's pin on the name.
fn actions(
    admission: &dyn td_alloc::Reservations,
    id: u64,
    bindings: &[Binding],
    out: &mut String,
) -> control::Result<()> {
    use control::Error::Limit;
    use td_encoding::control::HexField;
    let mut scratch = [0; 64];
    let prefix = control::ok_into(id, bindings.len(), &mut scratch)?;
    let mut total = prefix.len();
    for binding in bindings {
        total = total
            .checked_add(4)
            .and_then(|n| n.checked_add(binding.name.len()))
            .ok_or(Limit)?;
        for field in [binding.chord.unwrap_or(""), binding.arguments, binding.help] {
            let bytes = field.len().checked_mul(2).ok_or(Limit)?.max(1);
            total = total.checked_add(bytes).ok_or(Limit)?;
        }
    }
    td_alloc::reserve_string_in(admission, out, total).map_err(|_| Limit)?;
    td_alloc::push_str_in(admission, out, prefix).map_err(|_| Limit)?;
    for binding in bindings {
        td_alloc::write_fmt_in(
            admission,
            out,
            format_args!(
                "\t{}\t{}\t{}\t{}",
                binding.name,
                HexField(binding.chord.unwrap_or("").as_bytes()),
                HexField(binding.arguments.as_bytes()),
                HexField(binding.help.as_bytes())
            ),
        )
        .map_err(|_| Limit)?;
    }
    Ok(())
}

/// The raster's refusals on the wire: an argument outside its contract is
/// `protocol`, a size past a ceiling `limit`.
fn wire(error: raster::Error) -> control::Error {
    match error {
        raster::Error::InvalidArgument => control::Error::Protocol,
        raster::Error::Limit => control::Error::Limit,
    }
}

/// The text a composition shows, read from its draw stream onto the
/// surface's cell grid at its scale: every glyph lands in the cell its
/// origin names (an origin off the grid, a glyph straddling the top or
/// left edge included, names none), later draws over earlier ones, a fill
/// clears every cell it wholly covers, wholly clipped glyphs are absent,
/// rows are trimmed on the right and trailing blank rows dropped.
///
/// A proportional glyph (any family but the cell's) stands at a pixel,
/// not a cell, so it is read once the stream ends (`Grid::place_prose`): a scalar
/// a cell, in the order of its line, never over text drawn after it,
/// and a line may run past the grid's columns, to twice them, rather than
/// lose its end. Returns the grid's rows and columns and the text, of at
/// most that many lines.
pub fn text(composition: &dyn Composition) -> Result<(usize, usize, String), raster::Error> {
    let admission = td_alloc::Alloc::UNLIMITED;
    text_in(&admission, composition)
}

/// Reads the text with the caller's reservation allowance for temporary
/// storage and the returned UTF-8 string.
pub fn text_in(
    admission: &dyn td_alloc::Reservations,
    composition: &dyn Composition,
) -> Result<(usize, usize, String), raster::Error> {
    with_text(admission, composition, |visible| {
        let mut text = String::new();
        let refused = |_| raster::Error::Limit;
        td_alloc::reserve_string_in(admission, &mut text, visible.utf8_len()).map_err(refused)?;
        for scalar in visible.chars() {
            td_alloc::push_str_in(admission, &mut text, scalar.encode_utf8(&mut [0; 4]))
                .map_err(refused)?;
        }
        Ok((visible.grid().rows(), visible.grid().columns(), text))
    })?
}

fn text_reply(
    admission: &dyn td_alloc::Reservations,
    composition: &dyn Composition,
    id: u64,
    out: &mut String,
) -> control::Result<()> {
    with_text(admission, composition, |visible| {
        let grid = visible.grid();
        hex_reply(
            admission,
            out,
            id,
            format_args!("{}\t{}", grid.rows(), grid.columns()),
            visible.utf8_len(),
            |field| {
                visible.chars().try_fold(0, |used, scalar| {
                    let mut scratch = [0; 4];
                    let bytes = scalar.encode_utf8(&mut scratch).as_bytes();
                    let written = td_encoding::hex_into(bytes, field.get_mut(used..)?)?;
                    Some(used + written)
                })
            },
        )
    })
    .map_err(wire)?
}

fn with_text<R>(
    admission: &dyn td_alloc::Reservations,
    composition: &dyn Composition,
    read: impl FnOnce(Text<'_>) -> R,
) -> Result<R, raster::Error> {
    let surface = composition.surface();
    let layout = Grid::new(surface)?;
    let refused = |_| raster::Error::Limit;
    let mut cells = td_alloc::filled_vec(admission, layout.slots(), ' ').map_err(refused)?;
    let mut paint = td_alloc::filled_vec(admission, layout.slots(), (0, false)).map_err(refused)?;
    let mut reader = layout.reader(&mut cells, &mut paint)?;
    let mut prose = Vec::new();
    reader.record(
        |bounds, sink| composition.emit(bounds, sink),
        |glyph| td_alloc::push_in(admission, &mut prose, glyph).map_err(refused),
    )?;
    Ok(read(reader.finish(&mut prose)))
}

/// One painted frame: its surface and its pixels as tight RGB rows.
pub struct Frame {
    pub surface: Surface,
    pub rgb: Vec<u8>,
}

impl Frame {
    /// Adopt a painted XRGB buffer, dropping padding and retaining its capacity.
    pub fn from_xrgb(
        surface: Surface,
        stride: usize,
        mut pixels: Vec<u8>,
    ) -> Result<Self, raster::Error> {
        let len = XrgbBuffer::new(&mut pixels, surface, stride)?.pack_rgb();
        pixels.truncate(len);
        Ok(Self {
            surface,
            rgb: pixels,
        })
    }

    /// The frame as a binary PPM.
    pub fn ppm(&self) -> Vec<u8> {
        raster::ppm(self.surface, &self.rgb)
    }

    /// Consumes the RGB frame, reusing its storage for the P6 header and body.
    pub fn into_ppm(self) -> Result<Vec<u8>, raster::Error> {
        let admission = td_alloc::Alloc::UNLIMITED;
        self.into_ppm_in(&admission)
    }

    pub fn into_ppm_in(
        mut self,
        admission: &dyn td_alloc::Reservations,
    ) -> Result<Vec<u8>, raster::Error> {
        self.surface.check()?;
        let len = self.rgb.len();
        if len != self.surface.width * self.surface.height * 3 {
            return Err(raster::Error::InvalidArgument);
        }
        let mut scratch = [0; Surface::PPM_HEADER_BYTES];
        let header = self.surface.ppm_header_in(&mut scratch)?;
        td_alloc::resize_in(admission, &mut self.rgb, len + header.len(), 0)
            .map_err(|_| raster::Error::Limit)?;
        self.rgb.copy_within(..len, header.len());
        self.rgb
            .get_mut(..header.len())
            .ok_or(raster::Error::Limit)?
            .copy_from_slice(header);
        Ok(self.rgb)
    }
}

/// The embedded face, parsed once per process, for every frame the seam
/// paints.
fn face() -> Result<td_font::cell::CellFont<'static, Vec<u32>>, raster::Error> {
    static FACE: OnceLock<Option<Font>> = OnceLock::new();
    let font = FACE
        .get_or_init(|| crate::font::pinned().ok())
        .as_ref()
        // The face is a compile-time constant. A build whose face does not
        // parse cannot paint at all, which is the seam's limit, not a fault
        // of the request.
        .ok_or(raster::Error::Limit)?;
    raster::cell_font(font)
}

/// Paints the composition into a fresh buffer through the pinned face.
pub fn paint(composition: &dyn Composition) -> Result<Frame, raster::Error> {
    let admission = td_alloc::Alloc::UNLIMITED;
    paint_in(&admission, composition)
}

/// Paints through the pinned cell face with one reservation for the frame's
/// pixels. The RGB result reuses the XRGB allocation.
pub fn paint_in(
    admission: &dyn td_alloc::Reservations,
    composition: &dyn Composition,
) -> Result<Frame, raster::Error> {
    let surface = composition.surface();
    surface.check()?;
    let font = face()?;
    let stride = surface.width * 4;
    let mut pixels = td_alloc::filled_vec(admission, stride * surface.height, 0)
        .map_err(|_| raster::Error::Limit)?;
    let len = XrgbBuffer::new(&mut pixels, surface, stride)?.capture_rgb(composition, &font)?;
    pixels.truncate(len);
    Ok(Frame {
        surface,
        rgb: pixels,
    })
}

/// FNV-1a over bytes: a cheap equality witness for frames, not a hash for
/// anything adversarial.
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |hash, byte| {
        (hash ^ u64::from(*byte)).wrapping_mul(0x100000001b3)
    })
}
