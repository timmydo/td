# td-ui

td-ui is the std-only Rust toolkit that td-owned graphical programs
share. Today it carries the pinned Unifont face and wire codec, the XKB
keyboard translation, repeat policy and pointer decoding, the clipped XRGB
raster with its palette and scrollbar geometry, the Wayland client
connection over its own raw descriptor transport, and the client over it
(object table, registry, one toplevel surface with its buffers and frame
callback, the seat with its keyboard and pointer, the clipboard's data
device with its offers and sources, the pointer image and the turn loop),
all moved out of td-editor, with the chrome bands (`chrome`: the menu bar
and its panel, the wrapped text block, the tab strip and the status row)
that td-editor draws, and the paged list `List` built on the panel's row
painter, the single-line text entry `TextEntry`, the button strip
`Buttons` and the slider `Slider`, the widgets no scene drew, and the
terminal's reusable half: the VT parser and model, its renderer, the
keyboard chord encoder and the terminfo compiler; the PTY with its
threads is td-pty's (`td-pty/DESIGN.md`). td-editor is its first consumer; the installer front end
`td-setup` (its welcome page landed), td-portal's file chooser, td-photo,
the terminal `td-term` and the disk usage analyzer `td-dua` follow.
This document is the component contract and the starting point for
successive agents; the root `AGENTS.md` and `DEVELOPMENT.md` still govern
changes and submission.

## Status and scope

The crate exists and carries, unchanged in behaviour, what has moved out of
td-editor so far: the bounded XKB text-v1 keymap compiler (`keyboard`,
`xkb`), the explicit-clock held-key and repeat policy (`repeat`),
`wl_pointer` event decoding with axis-frame accumulation (`pointer`), the
core data-device decoding with the offer record and its budgets (`data`),
and the clipped, allocation-free XRGB painter over the pinned face
(`raster`): rectangle and glyph primitives, the integer scale, the warm
palette, scrollbar geometry, the text-run painter and the `Raster` that
writes a `Composition`'s draws into a caller-owned buffer, with the face's
provenance and licence texts embedded in `notices`; and the Wayland client
connection (`wayland`): display endpoint resolution from explicit
environment values, the bounded connect, request framing with at most one
descriptor per send, the receive path that owns every delivered right until
an event's consumer takes it, the startup and write deadlines, the unlinked
private pool file and the pointer image, over the private raw module `sys`
that `unsafe/td-ui.md` records; the same module's receive behind a safe
call (`rights::receive`) for a program that takes descriptors beside a
Unix stream's bytes from a peer of its own, at most `MAX_RIGHTS` (4) a
receive, each handed out as a `File` (td-web's file chooser answer,
td-web/DESIGN.md, "Form controls"); and the client over that connection
(`client`): the object table with its fixed and dynamic ids, the registry
with its budgets, the three globals every consumer binds, one toplevel
surface with SHM or imported DMA-BUF images and a shared frame callback,
the seat with the keyboard
and pointer its capabilities give (the keymap right consumed and compiled,
focus, held keys, the modifier snapshot and repeat timing applied, pointer
events decoded and the pointer image shown on enter), the clipboard's data
device with its offers, barriers and sources (the send right consumed and
handed on), and the turn loop that drives a consumer's `App` under the
startup deadline; and the chrome bands over the raster (`chrome`: the menu
bar with its drop-down panel, the wrapped text block, the tab strip and the
status row, which td-editor's scene composes and paints, and the list, text
entry, button strip and slider later consumers asked for). It mounts the
compositor's `proc_status` source. It reexports the shared `wire`,
`font` and `reportable` modules through `td-widgets`, so there is one Unifont face, one wire codec,
one rule for which characters a report prints and one reading of a
process's effective uid in the tree, and it owns the 8x16 cell constants every
consumer lays text out on.
td-editor depends on it by path and uses those modules through the crate's
public surface.

Newly built: `td-setup`, the second consumer, is a new crate whose
`welcome` page renders from the toolkit and whose Wayland turn loop
presents it as a live `App`, proven under the native compositor harness
(increment 6). Moved: td-portal's file chooser, the third consumer, renders
from the toolkit's raster and chrome bands (increment 7(c)) and its private
transport is now a live `App` over the shared client (increment 7(d)), the
old hand-rolled Wayland transport deleted. Its dialog is the first `App` to
own a Wayland object of its own, the privileged `td_portal_manager_v1` it
binds through its `Tag`. td-editor's window is the first `App` and
td-setup's the second; each of those owns no Wayland objects of its own.

Moved (increment 8(a)): the transport of td-editor's driven UI, the layer
an agent or a test operates a program through. `control` carries the
length-prefixed frame, the tab-separated ASCII envelope, the scalar and
byte codecs and the response formatters. `control_socket` publishes the
private Unix listener under td-editor's path and ownership contract;
`control_worker` is that transport's bounded thread, now generic over the
consumer's request type behind `Parse`; and `replay::run` is the
consecutive-frame runner behind a headless `--replay`. td-editor's control
socket, worker and replay run on them, wire-compatible with its
CONTROL.md; what a request means, and whether it may read or act, stays
the consumer's. Newly built (increment 8(b)): `driven`, the semantic
half, a `Controller` a consumer implements once over its own action
table, the generic verbs routed over the envelope, the text read back
from the draw stream and the painted frame, digested and paged; and the
raster's one XRGB-to-PPM writer, which td-setup's and td-editor's
previews now use. td-photo consumes the seam in its next increment.

Built and deleted (increments 11 and 13): the cell screen, a styled grid
a program written for a terminal painted in rows and columns, and the
window that presented it and polled the program's handler. td-news and
td-mail drew in it until increment 12, when each moved onto the widget
window below; a grid kept the terminal's shape, and that was the wrong
abstraction for a reader whose views are lists and texts. Nothing draws
in it now; the widget window kept its loop, without the grid, and its
section below describes that loop whole.

Newly built (increment 12): the widget window under "Widget window"
below. `window` is the same loop for a program that lays toolkit widgets
and an embedded document pane out over its surface instead of a grid:
its handler paints into a raster over the surface and reads the
keyboard's chords, the left button's press, drag and release in surface
pixels with Shift, wheel travel, the surface on configure, focus and the
close request. td-news and td-mail have moved onto it, with their lists
and td-editor's pane (`applications/updates.md#td-mail-and-td-news`),
and the cell screen and its window are deleted (increment 13).

Moved and newly built (increment 16): the clipboard's transfer owners
under `clipboard`, td-editor's `Outgoing` moved here with the destination
owner that makes the send's right nonblocking through the raw module's
two pinned `fcntl` status commands, and a bounded `Incoming` that reads
the selection's text whole; and the widget window's clipboard, a
`Clipboard` handed to the handler with every input, through which it
offers text as the selection at the press it is answering and asks the
selection for its text, which the window delivers as `Input::Paste`. The
editor's window keeps its own clipboard half over the moved writer. A
consumer can request a smaller text limit with `Incoming::begin_bounded`.
The receiver enforces it as bytes arrive.

Newly built (increments 17 and 18): the outline reader `sfnt` and its
coverage rasterizer `coverage`, and the atlas executor over them: the
coverage page `atlas`, the outline face `face` at one pixel size with its
`Cell`, and `Raster::with_face`, which executes the unchanged draw
stream's glyphs through that face (see "Outline faces and the glyph
atlas" below).

Pinned (increment 19): the JetBrains Mono Nerd Font as pinned upstream
data, at `/etc/fonts/jetbrains-mono-nerd` in the image and in the jail of
a program on `static-runtime`.

Newly built (increment 20): `Face::fit`, which fits an outline face to the
bitmap grid's cell; `typeface`, the style bytes and a face fitted at the
current scale; `pinned_face`, which reads the pinned face; and the widget
window's typeface, through which td-news and td-mail draw their text
(see "The grid fit" below).

Newly built (increment 21): the programs with their own windows take the
face for their live windows too, through `Raster::with_typeface`:
td-editor's file window and window preview, td-setup, the portal's file
chooser (`DialogConfig::typeface`, read once when the service starts),
td-photo and the task manager. Their still-image `--preview` output,
`--render-check` and in-process tests stay on the bitmap face, and each
`--font-license` output names where the outline face's notices ship.

Newly built (increment 22): `face_file`, the outline face's paths and
bounded read; the italic and bold italic styles (`Face::with_slant`,
`Face::style` over bold and italic); and td-term's cell painter
(`vt_render::render_with`), which draws through a face fitted to its grid
(see "td-term" below).

The toolkit reexports the terminal model and parser (`vt`), renderer
(`vt_render`), keyboard and pointer encoder (`vt_keys`) and terminfo
codec (`vt_terminfo`) from the no_std `td-widgets` crate. The native
corpus and PPM goldens live under `td-widgets/spec/vt` and
`td-widgets/spec/vt_render`. The toolkit owns the libvterm importer
`td-ui-import-libvterm`. The PTY with its reader, writer and
waiter threads is td-pty's (`UNSAFE.md`
§29), so that programs and tests needing only a terminal device do not
depend on the toolkit. The `mail`,
`news` and `web` jails allow neither the PTY's requests nor everything else this crate can call
(`applications/jail.md#per-application-allowlists`), so a program in
those packages that starts using more of the crate re-derives its list.
Newly built beside them: `vt_keys`, the chord encoder that replaces the
compositor's evdev key table, so the terminal reads the chords the
toolkit's keymap makes of any compositor's map rather than verifying
td's byte for byte; and the client's `activated`, `presented` and
`focus_serial` accessors the terminal's readiness and proof read.
`td-term/DESIGN.md` is the normative contract for all of it; this
document records only the toolkit's side.

Newly built (increment 24): a program run outside the image finds the
face on its host. `face_file::find` searches the user's and the host's
font directories after the image's, and `./install-fonts` installs the
pinned face, verified, where that search looks (see "Delivery and trust
position" below). A program that draws with Unifont for want of the face
says to run it.

Moved (increment 27): the editor core. td-editor's document model and
the controller, key profiles, layout, scene, clipboard capture, filling,
text bounds and dialog permits over it are `editor` and the `editor_*`
modules, so a program embeds the document pane through the toolkit alone
(see "Editor core" below).

Moved (increment 30): td-review, the integrator's branch review and
landing tool, from a raw terminal of its own (`stty`, the alternate
screen, its own escape decoder and a `less` pager) onto the widget
window. Its panes are rows of styled text over a scrolled region, so it
paints them in the raster's cells through `text_run` with the warm
palette and a `Scrollbar`, and reads the window's chords. It is the first
consumer to run its state machine off the window thread: every key can
start a git process that takes as long as the network does, so a worker
owns the program and the window paints the frame it sent last. Inputs
cross to the worker stamped with the newest frame painted whole a dwell
before the window read them, and the program's typeahead drop discards
those stamped before the frame that raised a confirmation (td-review's
`window.rs`). The toolkit
is unchanged. td-review is a recipe consumer packed into the image.
Its review pane then moved into the editor core's read-only document
pane (increment 31), so a diff is selected and copied as an article is
in td-news; the pane's inks keep its colours, and the reading keys,
selection and copy stay on the window thread, outside the stamps.

Newly built (increment 32): the message list `messages`, a chat
transcript with selectable text and whole-message copy, under "Shared
message list" below. td-agent (`td-agent/DESIGN.md` §4) is its planned
first consumer; nothing draws it yet.

Newly built (increment 33): the colour themes under "Themes" below.
`theme` holds six fixed palettes over the shared palette's roles, and
`Raster::with_theme` paints a draw stream's palette colours in one of
them. The widget window paints in its program's theme, moves to the
next on `F12` and keeps the choice in `theme_file`'s one-line file
under the program's configuration directory, so td-news, td-mail,
td-review, td-agent, td-dua and td-pass each keep their own. td-review's
three status inks moved here as `SUCCESS`, `WARNING` and `ACCENT`, so a
theme recolours its diff lines too.

Newly built (increment 34): `theme_file::Kept`, a window's theme with
the file it is kept in, which the widget window now holds and the
programs with windows of their own hold alike: td-editor, td-setup,
td-photo and the task manager paint their live windows in their theme
and move it on `F12`, each keeping its own file; the live installer
wizard runs without a home and keeps none. td-term and the portal's
chooser stay in `SAND` (see "Themes").

Newly built (increment 35): the key list `keys`, a program's keys and
the window's own shown over the frame on `F1`, under "Key list" below.
The widget window shows it for every program it serves, asking the
handler for its sections when it opens; a program that lists none shows
the window's own keys alone.

Newly built (increment 36): `keys::Overlay`, the key list as a window
keeps it, which the widget window now holds, so a program with a window
of its own keeps the same list by routing its keys, wheel and resizes
to it and painting it last.

Newly built (increment 37): one spelling and style for the key list's
rows. `keys::check` holds a program's rows to the keymap's own spelling
of its chords and to the list's style, `lines` shows every description
as a sentence, a left press closes the open list (`Overlay::press`, and
the widget window itself), and `keys::BUTTON` and `keys::ITEM` label a
program's pointer entry to it (see "Key list").

## Purpose and trust position

td-ui is target-zone source: it ships only inside the programs that embed
it, as a Cargo path dependency resolved offline from the checkout. It is not
a runtime library, a plugin host or a general Wayland toolkit, and it does
not claim third-party toolkit compatibility. Its themes are palettes
compiled in, chosen by name; a user cannot define one. It carries
no foreign payload and no external crate. Its manifest names eight td
siblings, td-alloc, td-coverage, td-draw, td-encoding, td-font,
td-keyboard, td-pixels and td-widgets. Its confinement tests pin the lock to the
toolkit, those eight siblings and their td-math and td-std dependencies.

A consumer names it as `td-ui = { path = "../td-ui" }`. That is the one
sibling-dependency spelling `builder/src/affected.rs` admits, and the
consumer's lock then lists exactly its own package, td-ui and td-ui's
own siblings (td-alloc, td-coverage, td-draw, td-encoding, td-font,
td-keyboard, td-math, td-pixels, td-std, td-widgets), and any
other td crate it names the same way (td-news, td-mail and td-agent also
name td's shared library crates, td-json, td-toml and td-fetch-client
among them). A program that depends on td-ui is built by a cargo recipe
that stages sibling source trees (`local_source_trees`, the td-net
shape); a flat-staged direct-rustc recipe cannot link a second crate.
td-portal, td-taskmgr, td-editor, td-news, td-mail, td-review, td-agent,
td-setup, td-mixer and td-term are built that way. Each stages `td-ui`, `td-widgets` (shared controls),
`td-keyboard` (XKB, translation and repeat), `td-draw` (drawing
commands, fixed-cell and hint runs, and palette roles),
`td-encoding` (the control protocol’s hex and framing codecs), `td-pixels`, `td-font`, `td-coverage`, `td-math` and `td-std` (td-ui's pictures, TrueType
reader, rasterizer, stroker, glyph cache, their arithmetic and its heap facade),
and `td-compositor` because td-widgets mounts the font and wire codec from
it, beside its own tree. td-portal, td-setup and td-agent stage further
siblings of their own. In the other direction the compositor's flat
recipe stages td-ui's `face_file.rs`, td-widgets' `font_search.rs`,
td-coverage's `atlas.rs`, `face.rs`,
`coverage.rs` and `std_math.rs` and td-font's `sfnt.rs` and `style.rs` beside its own,
since its chrome mounts them, and td-font's `tests/fonts/mod.rs` as
`tests/fonts.rs` for its session-tests build, so an edit to that test
encoder changes the compositor recipe too. A toolkit edit changes each
consumer's locally derived source identity and selects each consumer's
realized-output check.

## Public surface

The crate's `pub` items are the whole contract. Consumers use them through
`td_ui::` paths and nothing else; a consumer's confinement tests pin which
of its own files may name each module.

The toolkit reexports `charts`, `chrome`, `confirmations`, `filter`, `finder`,
`font`, `keys`, `list_model`, `menus`, `prose`, `raster`, `rich`,
`split`, `text`, `tree_table` and `typeface` from the no_std
`td-widgets` crate alongside the editor modules described under “Editor
core”. Callers supply geometry, events and drawing sinks. The same crate
owns the palettes, theme cycle, name parser and file encoding reexported
by `theme`. It validates application ids and builds theme paths from
supplied Unix bytes. The toolkit reads the environment, converts paths
to `PathBuf`, handles file I/O and owns the display connection.

- `CELL_WIDTH`, `CELL_HEIGHT`: the 8x16 bitmap cell. `font::pinned` is held
  to them by a test.
- `font`: the compositor's pinned Unifont face and index over td-font's validated PSF2 face.
  `pinned_in` takes one reservation policy for hex decoding, indexing
  and bitmap storage. `pinned` allows unlimited attempts. On storage
  refusal the error string is empty. Provenance and licences stay in
  `td-compositor/assets`.
- `wire` is the compositor's Wayland framing codec. `take_in` admits
  a complete payload before draining the input. On refusal the stream
  remains unchanged and the error string is empty. `Cursor::string_ref`
  and `optional_string_ref` lend validated fields from the message.
  `Cursor::new_in` takes the reservation policy for owned strings and
  diagnostics. Refused diagnostics still return an error with empty text.
  `Builder::new_in` admits outgoing fields including their padding and
  the header on first growth. It fills the header in the same buffer.
  A failed write prevents sending the message, including when a word
  setter has no immediate error return.
- `reportable`: the compositor's report-text predicate, mounted by `td-widgets` from
  `td-compositor/src/reportable.rs` unchanged, which says whether a
  character may appear in a line a reader parses as a record; td-term
  blanks what it refuses in a program name and a last-screen report.
- `proc_status`: `effective_uid`, the second field of a
  `/proc/<pid>/status` `Uid:` line, mounted from
  `td-compositor/src/proc_status.rs` unchanged; td-term's account lookup
  and the compositor's terminal-authority probe read it through one parser.
- `filter` supplies `Query`, `insert`, `matches` and `MAX_QUERY_BYTES`
  from `td-compositor/src/filter.rs` through `td-widgets`. Each controller
  holds its folded
  ASCII query inline. `insert` appends an accepted character, `backspace`
  removes the last one, `clear` empties the query and `as_str` borrows
  the active text. The finder folds each name at comparison time.
- `keyboard`, `xkb` and `repeat` are reexports of the no_std `td-keyboard`
  library.
  The keyboard API provides `Keymap::parse` over an XKB text-v1 map, `Modifiers`,
  `Stroke` (its chord, whether it repeats, and `text`, the printable
  character resolved before a Control or Alt chord lowercased it),
  `InputError`, `Selected`, and translation from evdev keycodes
  plus a compositor modifier snapshot to logical chords; `Held`, the
  control, alt and shift roles a snapshot holds (`Keymap::held`; a state
  the map refuses holds none), with its chord `prefix` (`C-M-S-` in that
  order, `-` for none) and the `parse` of one. The keyboard reexports
  `Held` from the no_std `td_encoding::control::driven` module.
  The eight prefixes are static strings. `Keymap::translate_into`
  writes to a caller's `KEY_BYTES` array and returns a `StrokeRef` over
  the written prefix. A `TranslationError` borrows any key and symbol
  names from the map. `translate` returns an owned chord or diagnostic.
  No display,
  descriptor, environment, action execution or clock is accessed. The
  bounded lexical envelope and the compatibility target are the ones
  td-editor/DESIGN.md records under "Implemented keyboard compiler"; that
  text remains the behavioural specification and moves here with the next
  documentation increment.
- `xkb`: `TypeCatalog`, `VirtualBinding`, `Selection`, `ResolvedType`,
  `Diagnostic`, the type-table half of the compiler that the keyboard
  compiler builds on.
- `repeat`: `Input`, the held-key set and repeat policy over an explicit
  millisecond clock: focus with held keys, modifier snapshots, timing,
  key press and release, arming, repeat and next-wake computation. The
  client owns one for its keyboard and applies the lifecycle half (map,
  focus, snapshot, timing, presses) itself, lending a consumer a read of
  the state and the repeat half: `arm`, `repeat`, `wait_ms` and
  `cancel_repeat`, and `held`, the roles the synchronized snapshot holds
  while focused, which a pointer press reads (none unfocused, before the
  snapshot or without a map).
- `pointer::decode` in `td-widgets` reads `wl_pointer` v5 through v7 events. The toolkit
  reexports `Event` and `Wheel` from the no_std `td_draw::pointer` module.
  `Wheel` accumulates smooth and discrete axis input into whole cell rows
  and columns per frame. `try_update` returns static errors.
  `update` owns the same text, or an empty string on reservation refusal.
  Both count rejected events toward the 256-event frame limit.
- `links`: `at`, the byte range of the link over a byte of a text,
  `around`, the same without the bound, for a caller walking the text
  once (td-mail's wrap, so it never splits a link a press could find),
  `whole`, whether a text is one link whole at any length, `stop`, the
  bytes that end one, and `MAX_BYTES`, the bound either side of a byte;
  under "Following links" below.
- `data`: `DeviceEvent`, `SourceEvent`, `device`, `source` and `offer`, the
  exact core data-device v3 schemas, and `primary_device`,
  `primary_source` and `primary_offer`, primary-selection v1's; `Board`,
  which of the seat's two selections a device serves, with its manager
  global and version, its request and send opcodes, and its schemas by
  board; `Offer`, the record the client keeps
  per server offer, with `mime`, its preferred supported text type,
  `image_mime`, its preferred picture type, and `announce` under the
  budgets; `UTF8` and `PLAIN`, the two text MIMEs a consumer offers and
  accepts; `PNG` and `JPEG`, the two picture MIMEs a paste may ask for;
  `OFFER_LIMIT`, `ANNOUNCEMENTS` and `MIME_BYTES`. The toolkit reexports
  `data` from `td-widgets`. The client uses `Board::source_ref` and
  `offer_ref` to validate complete events while borrowing send and offer
  MIME types from the message. `SourceRef` is the borrowed source event.
  Both methods admit diagnostics under the supplied policy. An empty
  error string reports a refused diagnostic.
  `Offer::announce_in` copies only the first supported spelling under the
  caller’s allowance. Refusal preserves the record and announcement count.
  `Offers` owns a board's selection and up to `OFFER_LIMIT` records.
  Registration admits storage before taking a retired id from the other
  board. Selection returns the other live ids in ascending order in a
  fixed array. One outstanding barrier marks the generations it covers.
  Replacing a record also clears its mark, so a callback cannot discard
  a later generation even if that too has already retired.
  `Board::text_request_in` encodes the preferred MIME directly from the
  selected record. `image_request_in` also retains the exact spelling
  for the consumer. Both admit all storage before the client sends the
  request and its endpoint.
- `raster`: `Rect`, `Scale` (1 through 4), `Weight`, `GlyphStyle` (its
  ink, background, weight, `font_style`, an `atlas::Style`, `family`,
  a `TextFamily`, and `size`, a `prose::Size`; `medium` and `regular`
  over an ink and a background on the cell at the default size, `bold`
  and `italic` the same style bold or italic, `with_family` the same in
  another family and `with_size` at another size), `TextFamily` (`Cell`,
  the
  default, and the prose families `Sans`, `Serif` and `Mono`, under
  "Proportional faces"), `Primitive`
  (`Fill`, `Glyph`, `Mark`, a scalar of the hint face in one ink, and
  `Image`, a fitted picture its composition names by id),
  `Draw`, `fill` (a `Fill` of a whole rectangle clipped to the damage,
  the one most widgets and clients stream), `Surface` and its axis and frame-byte
  ceilings from `td-draw`, its `Composition`
  trait (its `picture_scaled` lends `paint` an `Image` draw's fitted picture
  and integer magnification, defaulting to `picture` at its own size;
  a composition that emits none keeps the default, none),
  `Scrollbar` (thumb geometry and drag rounding from `td-draw`), `text_run`,
  `hint_run`, `cell_font` (a cell face borrowing the pinned bitmap and
  index), `Raster`, `Error`, the
  palette constants with the status inks `SUCCESS`, `WARNING` and
  `ACCENT` and the message list's `BUBBLE`, and `rgb` and `ppm`, a
  painted frame as tight RGB rows
  and as a binary PPM. `ppm_from_xrgb_in` writes a header and the visible
  RGB rows of a padded XRGB frame into one admitted buffer. A
  composition reports the surface it was laid out for and streams the draws
  inside a damage rectangle. The raster stores its caller-owned pixels in
  `td_draw::XrgbBuffer`, whose rows exclude padding and excess storage.
  It paints clipped fills, hint marks, fixed-cell glyphs from borrowed
  bitmap rows, and fitted pictures. The raster borrows checked 8x16 rows
  through `td_font::cell::CellFont`. Its headless `paint_bitmap` paints the
  same draw stream in its supplied colors, borrowing each cell from the
  caller and each picture from the composition. At an integer
  magnification it blends each visible source pixel across its span in place.
  `Raster::new` validates surface, font, stride and
  buffer before any write, and `Raster::paint` refuses a composition laid out
  for another surface. `Raster::with_face` lends the raster an outline
  `face::Face`, through which it executes every `Glyph` from then on;
  `Raster::with_typeface` lends it a `typeface::Typeface`'s face at the
  raster's scale, or leaves the bitmap face when it has none.
  `Raster::with_prose` lends it optional `prose::Faces`, sized at its
  scale and at each glyph's size, through which it draws every prose
  glyph, and
  `Raster::metrics` lends the `prose::Metrics` it draws prose with, the
  cell's without faces.
  `Raster::with_theme` paints every draw's palette colours in a
  `theme::Theme`'s; a raster given none paints in `SAND`, the palette as
  it is.
  The behavioural contract (clipping, the medium fringe,
  scrollbar proportions and drag rounding) is the one td-editor/DESIGN.md
  records under "Implemented reference-renderer contract"; that text moves here
  with the documentation increment.
- `sfnt`: td-font's TrueType reader, re-exported (`pub use
  td_font::sfnt`), its surface and contract td-font/DESIGN.md §1's. td-ui
  depends on td-font for it, on td-coverage for `coverage`, `stroke`, `atlas` and `face`,
  on td-draw for drawing commands, on td-pixels for pictures, and on td-alloc.
- `coverage`, re-exported from td-coverage (td-coverage/DESIGN.md):
  `Rasterizer` (`new`, `rasterize` an outline at a scale in
  pixels per font unit, `fill` a path and `fill_within` a clip
  rectangle too, `band_cells`, the accumulator's
  cells, `held_bytes`, the scratch it holds between covers,
  `with_edge_limit` and `edge_limit`, the edges a fill or stroke keeps,
  and `scratch_bound`, the most its scratch holds over a region of a
  width), `Mask`
  (its `width`, `height`, `left`, `top` and row-major `alpha`, with
  `clear` and a bounded `get`), `MAX_MASK_AXIS` and
  `MAX_OVERSAMPLED_AXIS`; a glyph's refusals are `sfnt::Error`. For
  paths: `Segment` (`Move`, `Line`, `Quad`, `Cubic`, `Close`), `Affine`
  (SVG's matrix in f64, with `IDENTITY`), `Region` (device pixels,
  right and bottom exclusive), `Rule` (`NonZero`, `EvenOdd`), `Work`
  (`new`, `left`), the sink `Spans` (`span`, `solid`), `ClipRect`
  (fractional device pixels), `FillError` (`Work`, `Edges`, `Size`,
  `Alloc`), and `BAND_ROWS`, `MAX_BAND_WIDTH`, `MAX_FILL_EDGES`,
  `MAX_POINT` and `DEFAULT_FILL_WORK`.
- `stroke`, re-exported from td-coverage: `Stroke` (`width`, `join`,
  `cap`, `miter_limit`, `dashes`,
  `dash_offset`), `Join` (`Miter`, `Round`, `Bevel`), `Cap` (`Butt`,
  `Round`, `Square`) and `Rasterizer::stroke` and `stroke_within`;
  under "Strokes".
- `atlas`, re-exported from td-coverage: `Atlas` (`new`, `with_keys` for an atlas resetting at fewer
  keys, `keys`, `page`, `epoch`, `len`, `is_empty`, `get`, `record`,
  `place`, `reset` and `take_dirty`), `Style` (`Regular`,
  `Bold`, `Italic`, `BoldItalic`), `Slot` (`Placed` with its `Entry`,
  `Blank`, `Missing`),
  `Entry` (its rectangle on the page and its bearing), `PAGE_WIDTH`,
  `PAGE_HEIGHT` and `MAX_KEYS`.
- `face`, re-exported from td-coverage: `Face` (`new` over the regular style's bytes, an optional bold
  style's and a pixel size; `sized`, the same over shared style bytes at
  a fractional size; `fit` over shared style bytes and a grid cell's
  width and height; `with_sizing`, `fit` or `sized` as a `Sizing` (`Cell`
  or `PixelsPerEm`) asks; `resized`, the face's styles again at another
  sizing with an empty atlas; `with_slant` over an italic and a bold
  italic style's shared bytes, covered at the face's size, which empties
  the atlas; `id`, unique within the process to each face made and to
  each `with_slant`, which a clone keeps; `cell`, `size` (unrounded),
  `pixels_per_em`, `atlas`, `take_dirty`, `style` (the style bold and
  italic ask for, as the face has it: bold italic falls to italic, then
  bold, and any style to regular), `glyph`, and `glyph_with` covering
  in a caller's `Scratch`; `sized_in`, `sized` in another face's atlas
  storage, reset, `page_in` for a single page font in that storage,
  and `into_atlas`, which gives it back), `Scratch` (the
  rasterizer, outline and mask a glyph is covered in), `Cell` (`width`,
  `height`, `baseline`, `pen`), `MIN_PIXELS_PER_EM`,
  `MAX_PIXELS_PER_EM` and `MAX_CELL_AXIS`; refusals are `sfnt::Error`.
- `typeface`: `Typeface` (`new` over the regular style's bytes and an
  optional bold style's, refused as a face fitted to the grid's cell at
  scale one is; `with_slant` over optional italic and bold italic
  styles' bytes, refused as `Face::with_slant` refuses them at scale
  one; `face` at a `Scale`, every style refitted when the scale
  changes).
- `prose`: `Faces` (`new` over Sans's and Serif's four styles' bytes
  each, refused as a `Refused` naming the family, style and
  `sfnt::Error`; `with_mono`, the monospace face's styles shared from a
  `Typeface`, refused with the `sfnt::Error` of a style or size it
  fails at; `set_mono` for replacement in place with sized faces and
  pages discarded only on success; `has_mono`;
  `pages_held`, `pages_made` and `page_keys`,
  the pages of other sizes held and made and the keys they reset at; a
  clone shares the bytes and sizes its own
  faces), `Size` (`DEFAULT`, `new` refusing a size outside the bound,
  `clamped`, `is_default`, `pixels` at a `Scale`), `overhang`, an em at
  a size, `Metrics` (`new` over optional faces at a `Scale`, `scale`,
  `proportional`, `line`, `line_at`, `top_at`, `reach_at`, `advance`,
  `advance_at`, `source`, `width` and `width_at`), `Reach` (`above`,
  `below`), `LineBox`
  (`height`, `baseline`), `Source` (`Cell`, `Family`, `Mono`,
  `Bitmap`), `Run` (`text`, `style`, `tag`), `wrap`, `wrap_at_most`,
  `Line` (`width`, `pieces`, `glyphs`, and `hit`), `Piece` (`run`,
  `tag`, `style`, `text`, `left`, `right`, `glyphs`), `Placed` (`x`,
  `scalar`), `draw`, `shown`, and `SIZE`, `MIN_SIZE`, `MAX_SIZE`,
  `PAGES`, `PAGE_KEYS`, `ATLAS`, `CELL_BASELINE`, `UNIT`, `OVERHANG` and
  `MAX_MEASURES`; pure,
  under "Proportional faces".
- `face_file`: `DIR`, `INSTALLED` (the same directory under the XDG
  data home) and the four styles' file names (`REGULAR`, `BOLD`,
  `ITALIC`, `BOLD_ITALIC`); `NOTO_DIR` and `NOTO_INSTALLED`, the
  proportional families' directories; `Family` (a family's two
  directories and four styles' names, with `places`, `host_places` and
  `find` for that family) and `Family::MONO`, the constants above,
  `Family::SANS` and `Family::SERIF`; `SETTING` (`TD_UI_FACE`), the
  variable whose value a program passes, and `wanted`, whether that
  value asks for the face (all but `bitmap` do); `Place`, `places` and
  `host_places`, where the monospace face is looked for, and `find`, the
  bounded search of them (`SEARCH_DEPTH`, `SEARCH_ENTRIES`), each
  `Family::MONO`'s; `INSTALL_HINT`, what a program without the face says
  to do; and `read`, the bounded read of one file. td-term reads the
  four styles through it.
- `text`: `wrap`, the greedy word wrap of a string into rows of at most
  a number of characters (whitespace runs as one space, an overlong word
  split, empty text one empty row, no columns the whole text as one
  row). The no_std `td_draw::cells::wrap` yields rows of characters
  without allocating. `text::wrap` collects them for the toolkit.
  The key list shares the row iterator. The toolkit adapter wraps
  td-pass's prompt, td-setup's welcome page and each line of
  td-pinentry's dialog text.
- `theme`: `Theme` (`name`, `colors` in `KEYS` order, `prefers_dark`, `map`, a colour
  as the theme draws it; `primitive`, a draw's colours mapped; `next`),
  `ROLES` and `KEYS`, the shared palette's colour for each role; the six
  themes `SAND`, `HARBOR`, `MOSS`, `ROSE`, `DUSK` and `EMBER`, and
  `THEMES`, their order; `named`; `CHORD`, the widget window's key;
  `FILE`, `MAX_FILE_BYTES`, `parse` and `text`, the file's name and
  contents; `MAX_APP_ID` and `path`, where a program's file is given the
  configuration and home directories. The no_std `file_path_in` validates
  the id before reserving storage. `write_text` sends the name and newline
  directly to the caller's sink. `text_in` admits a complete owned copy
  and the legacy `text` returns an empty string on refusal. Under "Themes"
  below.
- `xdg`: `Base`, the per-user base directories; `dir`, the one rule
  (the variable when its value is absolute, else the fallback under an
  absolute `HOME`, else none: never a relative or shared directory),
  pure; `parts` borrows the selected root and fallback suffix for
  callers supplying storage. The no_std `td_widgets::xdg::Base` selects
  from Unix bytes. Its `dir_in` distinguishes a missing root from refused
  path storage. The toolkit's optional `dir` returns none in either case.
  `from_env` reads the process environment.
  `theme::path`, td-mail's draft directory and td-agent's configuration
  file and state directory use this selection; td-mail finds its
  configuration, cache, state and data, td-news its configuration and
  cache, td-photo its configuration and cache, td-review its
  configuration and td-agent its data through `from_env`. The shared
  `font_search::Roots` applies the same absolute-path rule to the font
  search. The compositor and evaluator mount it without `xdg`.
- `theme_file`: `host_path`, `theme::path` from the process's
  environment; `read`, the bounded read of the theme a file names, none
  when there is no file; `write`, its whole replacement; and `Kept`, a
  window's theme and its file (`default`, `SAND` keeping nothing; `load`
  from a path and `host` from a program id, each with the notice a bad
  file gives; `theme`; `advance`, which moves the theme and writes it,
  returning why it was not kept).
- `keys`: `Row` and `row`, a key and what it does; `Section`, a titled
  block of rows (`new` from `(keys, what)` pairs); `window`, the
  window's own section; `check`, `check_style` and `spelled`, the rows'
  spelling and style, with `SPACE` and `WORDS`; `Line` and `lines`, the
  list as text, and `sentence`, a description as it shows; `Help`, the
  list's state (`open`, `close`, `is_open`, `first`, `key` with its
  `Step`, `clamp`, `wheel`); `Panel`, its place over a surface (`new`,
  `page`, `columns`, `emit`); `Overlay`, the list as a window keeps it
  (`open`, `lay_out`, `key`, `press`, `wheel`, `emit`, `is_open`,
  `help`, `lines`); `CHORD`, `BUTTON`, `ITEM`, `MAX_KEYS_COLUMN`,
  `MIN_WRAP`, `MAX_COLUMNS`, `MARGIN`, `TITLE` and `TITLE_HINT`. Pure.
  Under "Key list" below.
- `rich`: `Rich`, a styled section's text built piece by piece from
  its source (`new`; `block`, `gap`, `text`, `put`, `line` and `link`;
  `source`, `shown`, `target`, `look_at`, `source_slice`, `look`, `changes`,
  `block_at`, `blocks`, `prefix` and `extra_bytes`), `Block` (start, width
  and code flag), `Look` (`BOLD`,
  `ITALIC`, `STRIKE`, `CODE`, `QUIET`, `MONO`, `LARGE`, `LARGER`),
  `Error` and the bounds `MAX_BYTES`,
  `MAX_PREFIX_CHARS`, `MAX_LINK_BYTES` and `MAX_RECORDS`; under "Styled
  sections".
- `pinned_face`: `load` from `host_places`, `load_in` given places and
  `load_from` a directory, the regular style through `face_file::read`;
  `SETTING`, re-exported; and `load_or_note` and `load_in_or_note` given
  places, which take that value, draw with Unifont without reading
  anything when it is `bitmap`, and otherwise say on standard error why
  a program draws with Unifont instead and `INSTALL_HINT`; and, for a
  terminal, `styles_from` a directory and `styles_in` given places, the
  four styles as one `Face` sized as a `Sizing` asks, read from the one
  directory that holds the regular style and refused whole if a style
  is missing or refused, with `styles_or_note` and `styles_in_or_note`
  taking the setting and saying so as the regular loaders do; and, for
  a widget program whose glyphs are bold or italic, `load_styled_from`
  and `load_styled_in`, the four styles as a `Typeface`, refused whole
  as the terminal's are, with `load_styled_or_note` and
  `load_styled_in_or_note`; and, for a program that draws prose,
  `prose_from` two directories and `prose_in` given places, Noto Sans
  and Serif in four styles each as `prose::Faces`, a refused face
  naming its file, with `prose_or_note` and `prose_in_or_note`, which
  take the setting and the program's monospace `Typeface` to share and
  say on standard error why its prose draws on the cell instead.
- `hint`: the hint face, a hand-authored 4x5 glyph (`WIDTH`, `HEIGHT`,
  `ADVANCE` 5) per printable ASCII scalar, `glyph` and the pixel `width`
  of a text; a scalar it lacks is a box. It is the small lighter text a
  button shows under its caption (`Button::emit_hinted`), never body text.
- `chrome`: `Bar` with its `Panel`, `Block`, `Strip`, `Button` and
  `Buttons`, `Slider` with `KNOB_WIDTH`, `Status`, `List` and
  `TextEntry`, the `Row` a panel paints, the `Item` a list paints, the
  `Field` a text entry paints and `step`, the bands, the paged list, the
  slider and the text entry a td-owned window shares, over `raster` and
  independent of any scene. The bar, a panel's rows, the tab strip, the
  button strip (a slider beside it) and the status row are each `ROW` (24)
  reference-renderer pixels tall, of 8x16 cells, scaled by the surface;
  the text block wraps in 16-pixel cell rows. `Bar` fills the first row
  and lays its labels from cell one, three cells apart, and answers a
  header hit. Its `Panel`,
  under a header and clamped to the right edge, is `PANEL_WIDTH` (320)
  pixels wide with one row per entry, at most `PANEL_ROWS` (13), and
  exists only with a status row's height below it; it paints each `Row`
  with the selected one highlighted, a disabled one dim, a checked one
  prefixed and the shortcut at the right edge, and `step` walks the
  enabled rows with wrap. `List` shares that row painter over a
  scrolling window the caller owns: `ROW`-tall rows filling a
  rectangle, the same highlight, dim and prefix, a marked row starred
  and an optional right-aligned `Item` column, empty rows below left
  chrome, and a scrollbar in a `SCROLL_GUTTER` (16)-pixel gutter at its
  right, all inside a `BORDER` bezel a scaled pixel wide round the
  rectangle, as a `Button`'s, so a list's bounds show against a field or
  pane beside it. The bezel takes no row geometry: `rows`, `row`, `body`
  and `hit` are the rectangle's as without it, and the rows and the thumb
  paint clipped inside it, so a row's outermost pixels are the bezel's
  and a thumb at the top of the track loses a scaled pixel, and at its
  foot whatever of the bezel the remainder below the rows leaves over
  it; `reveal` keeps the selection shown, `reveal_within` keeps a
  margin of rows shown on each side of it too where the list has them,
  the window stopping at the list's ends and the margin clamped to the
  whole number below half the rows, `(rows - 1) / 2`, so a large one
  centres the selection (an editor's `scrolloff`), and `hit` maps a
  point to a row. `Block` wraps a caption at its columns, the
  width less a cell each side, over up to `BLOCK_ROWS` (15) rows, a
  newline starting the next, at most `BLOCK_SCALARS` (`BLOCK_ROWS` * 73)
  scalars visited. `Strip` lays `TAB_WIDTH` (160)-pixel tabs from the left
  keeping the active one in view and clipping a tab that a narrower
  surface cannot hold, painting the active one paper and the rest chrome
  under a top and right border, a dirty tab starred and a `CLOSE_WIDTH`
  (24)-pixel close mark at its right; with no tabs it still fills its row.
  `emit_with_icons` can reserve a 16-pixel square and a 4-pixel gap
  before each marked title. Paint into `icon` afterwards, clipping to
  the surface. Narrower than 44 visible logical pixels, the tab drops
  its icon. `title_columns` reports the number of whole visible cells,
  counting the star, under the same inset and clipping rules. It requires
  a vertically complete row. These options leave hit geometry unchanged.
  Document tabs retain that default. `with_close_buttons(false)` gives
  resource tabs the close-mark space for their labels and removes the
  close hit region. `hit` returns typed `Select`/`Close` intents only on
  the visible surface, including when a tab is partly clipped.
  `selection` handles `Previous`, `Next`, `First` and `Last`, wrapping
  previous/next and returning no selection for an empty strip. The caller
  stores the returned active index and chooses keyboard bindings; the
  strip's overflow layout keeps that active tab visible.
  `Status` shows one line in whole cells, the width less a cell each side
  and at most `STATUS_COLUMNS` (512), a control scalar blank and the last
  cell an ellipsis when the line is longer, under a top border; `frame`
  paints the row without a line for a consumer laying out its own status.
  A status row may instead be `Segment`s (`Status::emit_segments`, or
  `segments` on any `ROW`-tall rectangle over a `CHROME` ground its
  owner paints): each a label, drawn in `LINE_NUMBER` ink and empty for
  none, a value in its `Emphasis`'s ink (`INK`, `WARNING` or
  `MISSPELLED`), a group (from the row's start, or at its `end`) and an
  optional meter, a share `used` of `whole`. `segments_cells` is their
  width: each one's label, a space when it has a value too, and value,
  with `SEGMENT_GAP` (3) cells between any two, so a row is exactly as
  wide as its items joined by ` | ` and its owner fits it to its
  columns, dropping or shortening items, as it would that line. The
  start group lies from a cell in, the end group so its last ends a cell
  short of the right, and the start group is cut `SEGMENT_GAP` short of
  the end group's first, with no rule after the last segment it holds
  and no segment started with less than a cell left; an end group wider
  than the row lies from a cell in, cut at its right, and no start
  segment is drawn. A `BORDER` rule a scaled pixel wide stands in
  the middle cell of each gap within a group, inset five pixels from the
  row's top and foot; none stands between the groups. A meter takes no
  cells: a `BORDER` track two pixels high under its value's cells, two
  above the row's foot, clear of the glyph cell, filled from its left to
  the share (`used` past `whole` full, a `whole` of nothing empty) in
  `SELECTED`, or the value's ink when it is emphasised.
  `TextEntry` is one `ROW`-tall paper field inside a `BORDER` bezel a
  scaled pixel wide, as a `Button`'s, so a field's bounds show against
  the list or pane under it; the bezel lies in the text's cell inset, so
  the columns, `hit` and `reveal` are as without it. The caller drives it
  with a `Field`: the text from the first shown column, an optional
  selection filled `SELECTED` focused or `INACTIVE_SELECTION` not with
  the ink flipped over it, a one-pixel `INK` caret the caller blinks, a dim
  placeholder when empty, and a masked mode drawing a fixed mask glyph
  per character; `reveal` keeps the caret shown and `hit` maps a point to
  a caret column. Each streams its fills and glyphs inside a damage
  rectangle and reads nothing but its inputs; a draw-stream oracle pins
  each, and the status band, the list and the text entry are rasterized
  whole to pixels. td-editor's `Geometry` and `Scene` compose the bands
  and its `--preview` stays byte-identical.
  `Well` is a paper field for something its owner draws, such as an
  editor pane: a bezel a scaled pixel wide set `WELL_MARGIN` (6) logical
  pixels in from its rectangle, on paper, and `inner` a further
  `WELL_PADDING` (4) in from the bezel, where the held thing lies, each
  inset at most half its side. `Well::height(h)` is the well's height
  for a held height `h`. The bezel is `BORDER`, or `SELECTED` while
  what it holds has the focus, so the field shows where typing goes;
  paper on the selection is a pair the theme floors hold. The margin is
  four bands and the face one fill, so damage inside `inner` streams
  paper alone.
- `entry_model`: `EntryModel`, the editing state a `TextEntry` paints:
  text bounded at a byte `limit`, at most `MAX_LIMIT` (1 MiB) and
  reserved at construction so no edit reallocates. `new_in` and `lines_in`
  take a caller reservation policy. The caret, selection anchor and first
  shown column count characters.
  `act` takes an `Action` (`Move` by a `Motion` with `extend`,
  `SelectAll`, `Backspace`, `Delete`, `DeleteWordLeft`,
  `DeleteWordRight`, `Insert`) and answers `Changed`, `Moved` when the
  caret or the shown selection moved, or `Ignored`; `Action::from_chord`
  is the default binding set (arrows, `C-` words, `S-` extends, Home,
  End, Backspace and Delete with `C-` for words, `C-a`, one printable
  character), and clipboard chords stay with the consumer. `paste` and
  `set_text` take text whole or refuse it, a control character or a
  line or paragraph separator as `Control` and a result past the limit
  as `Limit`, so the entry holds one line without a tab. `lines` makes
  a text area's entry, whose text also takes `\n` and whose `Home`
  and `End` are its caret's line's; `Up` and `Down` move a line,
  keeping the column or a shorter line's end, to the text's ends from
  its first and last lines (one line's do not move), and `TextStart`
  and `TextEnd` go to its ends; painting its lines is the consumer's
  (td-web's text areas), not `TextEntry`'s. `set_text`
  leaves the caret at the end with no selection, also for the same
  text. `copy` and `cut` hand the selection out as the clipboard's
  `Arc<str>`; `selected_text` borrows the same UTF-8 range without allocating.
  `set_masked` makes all three refuse with `Masked` and the word
  motions and deletes go to the ends. `place` maps a pointer point
  through `TextEntry::hit`, and `put` sets the caret by column for a
  consumer laying the text out itself (td-web's page fields, in the
  page's font); `drag` extends to any point, one column
  past a field edge, so a `reveal` after each drag event scrolls;
  `reveal` scrolls, an edit keeps the first shown column inside the
  text, and `field` gives the painter its `Field`. The bytes an edit
  leaves past the new end are zeroed in place, `clear` zeroes the whole
  text and drop the buffer, best effort as the editor core's is; a
  key's chord, a paste's source and the copies `copy` and `cut` return
  are outside the model. `Debug` shows the length, never the text. The
  masked mode is still no trust boundary (see "Invariants").
- `list_model`: `ListModel`, a `List`'s count, selection and first shown
  item, the geometry passed in on each call. The selection is a
  position: `set_items` takes a new count from a filter or a reload
  together with the position the selected item now holds, or none, so
  the consumer re-selects by its own identity. `step` takes a `Step`
  (`Up`, `Down`, `PageUp`, `PageDown` by the shown rows, `Home`, `End`;
  `Step::from_chord` the defaults) without wrapping; it, `select` and
  `press` through `List::hit` show the selection even when it is
  unchanged, and `scroll` moves the window alone. Each answers a
  `Change` naming whether the selection, the window or both changed.
  `relayout` follows a resize, and `with_margin` keeps rows shown
  around the selection through `reveal_within`. `window` names the item
  range a consumer hands `emit`, which paints through `List::emit` with
  no row highlighted when nothing is selected. Activation, a double
  press and filtering stay with the consumer. `scrollbar_pointer` takes
  the primary button's press, move and release before item handling and
  returns a `Change` when consumed, including an unchanged disabled bar,
  or none off the gutter without a grab. A thumb press keeps the grab
  offset; a press elsewhere in the gutter jumps the thumb's centre there.
  Motion and release scroll outside the list too, clamped to the ends,
  without selecting or activating an item. The press's geometry and exact
  first row anchor rounding, so a stationary click does not jump and small
  motions do not accumulate error. Release, changed geometry, item updates,
  selection, steps, row presses, wheel scrolling and relayout end the grab;
  the consumer calls `cancel_scrollbar` on lost input or an overlay.
- `messages`: `Message` (built from `new` with `text`, `rich`,
  `picture`, `section`, `excerpt`, `status`, `verdict`, `action`,
  `source`, `collapsed`, `side` and `time`), `Side`, `Tone`, `Point`,
  `Shown` (with `Image`), `Tip` and `Target`, `Key` with `from_chord`,
  `Event`, `Outcome` (with `Link`), `Error` (with `Styled` and
  `Picture`), the budgets (`MAX_PICTURE_ROWS` and `MAX_PICTURE_BYTES`
  among them) and
  `COPY_LABEL`, `COPY_ICON`, `COPY_TIP`, `ICON_CELLS`, `MAX_ACTION_CHARS`,
  `MAX_TIME_CHARS` and `MORE`, and `Controller`, the message list under
  "Shared message list" below.
- `picture`: `Picture` (`new`, `width`, `height`, `bytes`, `fit_size`
  and `fit`), `Fitted` (`pixel`, and `transparent`, cleared pixels a
  painter draws into), `Error`, `MAX_PICTURE_AXIS` and
  `MAX_PICTURE_PIXELS`, under "Pictures" below.
- `notices`: `FONT_PROVENANCE`, `FONT_COPYING` and `FONT_LICENSE`, the
  texts beside the face in `td-compositor/assets`, embedded at compile
  time for a program's `--font-license` output, and `OUTLINE_FACE`, one
  literal naming the outline face and where its notices ship.
- `open`: `link`, which starts the browser on one whole link,
  `link_on`, the same on a display the caller names, `url`, the same on
  a URL a program lists from markup, `url_on`, that on a display the
  caller names (td-term's OSC 8 links), `is_url`, whether `url` takes a
  URL, and `file`, the same on a local file the program wrote; under
  "Following links" below.
- `viewer`: td's PDF viewer for a program that saves or shows
  documents (td-pdf/DESIGN.md §8.5): `is_pdf`, whether a document is
  a PDF by its declared type and name and the signature in its first
  `HEAD` bytes, never one alone; `find`, td-pdf-view beside the
  program's own file, when the program is not on a `WAYLAND_SOCKET`
  descriptor; `beside`, that file's test for a given program file;
  and `open_file` and `open_stdin`, which start it on a file or on its
  standard input as the opener starts a browser, with no shell and
  without the program's `WAYLAND_SOCKET`, `open_file` handing a file
  the viewer refuses (its exit status `REFUSED`) back to the program;
  under "Following links"
  below.
- `wayland`: `Endpoint` and `endpoint` (from the `WAYLAND_SOCKET`,
  `WAYLAND_DISPLAY` and `XDG_RUNTIME_DIR` values a consumer passes),
  `connect`, `Connection` (`new`, `send` with at most one borrowed file,
  `words`, `take`, `read_more`, `budget`, `pop_descriptor` with the
  pending `descriptors` count, the `wait` and `startup_deadline`
  accessors, and `waker`), `Waker` (`wake`; `Clone`, `Send`, `Sync`), the
  budgets `READ_BYTES`,
  `PENDING_BYTES`, `DESCRIPTORS`, `WRITE_DEADLINE`, `CONNECT_DEADLINE` and
  `IDLE_WAIT`, `backing_file`, `backing_file_in`, `CURSOR_WIDTH`, `CURSOR_HEIGHT` and
  `cursor_pixels`, and `peer`, the test support: `drain` reads the far
  end of a socket pair a consumer's tests own (giving a blocking end the
  idle wait as its read timeout when it has none), and `push_descriptor`
  queues a right under the reader's bound without a socket; both are
  public because a consumer's tests are another crate, and `drain` is
  held to the connection's byte and right budgets. The FIFO itself is
  never lent out: a consumer pops rights one at a time in arrival order
  and cannot reorder or extend them. Errors are strings under the
  module's own `Result` alias, as the wire codec's are; a consumer that
  glob-imports the module shadows `std::result::Result`. Its behavioural
  contract is the transport invariant below. `sys`, the raw module
  beneath it, is private to the crate.
- `client`: `Client<T>` over one `Connection`, with the consumer's own
  object kinds as `T: Tag` (`retired` says which of them wait for
  `delete_id`) inside `Kind<T>`, beside the client's own (the fixed slots,
  pools, buffers, frames, the pointer image's, the seat, keyboard and
  pointer, and each board's manager, device, sources and sync barriers,
  with their retired states, each naming its `Board`); the fixed ids
  `DISPLAY` through `TOPLEVEL` and
  the budgets `OBJECTS`, `GLOBALS`, `NAME_BYTES`, `BUFFERS`,
  `MESSAGES_PER_TURN` and `INITIAL_DEADLINE`; `new`, the table (`allocate`
  and `set_tag` for the consumer's own objects, `kind` for any slot), the
  registry (`find_global`, `global_name`, `globals` for a consumer that must
  assert the compositor advertised an exact global set, `bind`, `required`,
  `is_required`, `forget_global`), the toplevel (`set_title`, `set_app_id`,
  `commit`,
  `acknowledge`, `close`), presentation (`can_present` and `present`, which
  refuses an extent the raster could not paint, then paints through the
  caller's closure into the reused raster and submits under the three-buffer
  rule; `present_changed`, the same for a closure told whether the raster
  holds the last frame at this extent that answers the pixel rows it
  changed (`Changed`), at most `DAMAGE_BANDS` bands). The no_std
  `td-draw::Changed::into_bands` clips, sorts and merges those ranges
  in the painter's storage. Without a held frame the damage is full.
  `td-draw::Repaint` retains the pixels and the frame that last changed
  each row. It reserves both buffers before painting, invalidates on a
  failed paint or presentation write, and supplies contiguous stale
  rows for each released buffer. Scrubbing includes spare pixel capacity.
  After `Bound`, `bind_dmabuf` opts in to default v4 feedback for a
  verified device. `dmabuf_enabled` reports whether that device and
  explicit linear XRGB8888 are usable. `import_dmabuf` queues creation,
  `dmabufs` exposes slot states, `present_dmabuf` commits a completed
  image and `discard_dmabuf` frees an available or failed slot.
  The client also exposes `buffers`, `pixels`,
  `frame_callback`, and `scrub_frames`. With `retry_live_pool_writes`, after
  the first submitted frame a full pool filesystem or exhausted quota defers
  the frame or pointer image. The event loop keeps servicing input and other
  work, writes the storage error directly once per pending operation, and retries at
  one-second intervals. The no_std `Retry` decides when to defer and
  report. The host classifies storage errors and compares device and
  inode. On a deferred unlink failure, the no_std `endpoint::Residual`
  retains the empty file and its name. Retry and cleanup skip the path
  if the identity check finds a mismatch. A released buffer
  of the wrong size is retired before allocating its replacement. A partial
  frame stays private and forces a full
  repaint on retry. Initial presentation and frame scrubbing still propagate
  errors. A client created with `with_pool_diagnostics` supplies one
  allowance for retaining frame, cursor and frame-scrub error messages. The
  standalone `backing_file_in` accepts a borrowed allowance. Widget
  handlers opt in through `Handler::retry_live_pool_writes`.
  The review, mail and agent windows keep polling through a deferred frame.
  Keys, clicks, wheel input and pending paste cannot act on unseen controls.
  Input resumes at the compositor’s callback for the recovered frame.
  The handler receives `frame_submitted` only for a successful submission
  with the key list closed.
  The client also owns the
  devices (`seat`, `keyboard`, `pointer`, `entered` for the pointer's enter
  serial, `input` for the keyboard's state, and the repeat half of that
  state a consumer drives: `cancel_repeat`, `arm`, `repeat` and
  `wait_ms`), the clipboard (`clipboard` for a live data device,
  `selection` and `selection_mime` for the seat's selection and its
  preferred text type, `receive` to ask it for its text over a consumer's
  endpoint, `offer_selection` to offer text at a serial,
  `withdraw_selection` to destroy the live source without one, and
  `source` for the live source whose text the consumer keeps;
  `want_primary` before the initial roundtrip asks for the primary
  selection too, read through `primary`, `primary_mime`,
  `receive_primary`, `offer_primary` and `primary_source`),
  the pointer image's `cursor`, the state accessors `bound`, `configured`
  and `closed`, `activated` (whether the last applied toplevel configure
  carried the xdg `activated` state), `presented` (the buffer the last
  `present` attached, until another replaces it) and `focus_serial` (the
  keyboard enter's serial while the surface has focus, so one focus can be
  told from the next), `words`, `send` and `pop_descriptor` with the pending
  `descriptors` count, `needs_descriptor` for keymap, format table and send rights the
  client consumes, `connection` for the schedule inputs, and `handle`, which
  takes the consumer's clock, consumes what is the client's in an event and
  returns the no_std `Handled` specialized to an owned descriptor. Its
  outcomes are `Done`, `Bound`, `Configure`, `CloseRequested`,
  `FrameDone`, `GlobalRemoved`, `Capabilities`, `SeatRemoved`, `Keyboard`
  with a `KeyboardEvent` (`Keymap`, `Focus`, `Ready`, `Key` with its serial,
  key and `Stroke`, `Refused`, `Held` with the roles a modifier snapshot
  holds), `Pointer` with the decoded `pointer::Event`,
  `Clipboard` with a `ClipboardEvent` (`Selection`, `Send` carrying the
  right to write the offered text to, `Cancelled`, `Released`), `Primary`
  with the same for the primary selection, or
  `Unhandled` for the consumer's own objects. `App` (`client`,
  `needs_descriptor` for the consumer's own rights, `descriptor_wait`,
  `tick`, `event`, `end_turn`, `draw`) is what `run` drives: the registry
  request and initial sync under the startup deadline, then, until the
  client is closed, at most `MESSAGES_PER_TURN` events per turn with one
  event parked while its right has not arrived (the client's keymaps and
  sends and the consumer's rights alike, cancelling repeat), the consumer's
  end of turn and draw, and the transport's wait. `unconfigure` and
  `input_mut` are test support, public because a consumer's tests are
  another crate and hidden from the crate's documentation.
- `control`: `MAX_FRAME`; `Error` (`Protocol`, `Limit`) with its `code`,
  and `Result`; `ErrorCode`, the one method a consumer's error type gives
  so its codes can travel, and `valid_code`, the grammar of a code;
  `Refusal<E>` (`id`, `error`) with `response`, `response_in`,
  `response_into` and `append_response` for the error line, `ok` and
  `ok_into` for success, `Pending` for job admission, and `Reply` for
  bounded writes including `reserved` and `success` groups. `MAX_REFUSAL`
  and `MAX_PENDING` bound the error and pending lines.
  `Parse`, the request type a worker parses off the
  wire; `Decoder` (`push`, `push_with`, `payload`, `finish`), `frame`,
  `frame_into` and `append_frame`; `Envelope`
  (`id`, `name`, `args`) and `envelope`, generic over the consumer's error
  so its parser can `?` through; and the codecs `decimal`, `size`,
  `boolean`, `HexField`, `hex`, `hex_into`, `unhex`, `unhex_into` and
  `append_unhex`.
- `control_socket`: `Socket` with `bind`, `accept` and `close`, the
  private listener publication under "Private socket publication" below.
- `control_worker`: `CONNECTIONS`; `Worker<R>` (`start` and
  `start_with_storage` for an `R: Parse`,
  `try_request`, `close`) and `Job<R>` (`request`, `is_live`,
  `respond_with`, `respond`), the bounded transport under "Bounded
  worker" below.
- `replay` provides the consecutive-frame runner over a consumer's
  handler. `run` owns the input scratch, `run_in` borrows it with an
  admission policy and `run_reusing` borrows input and reply storage.
- `driven`: `KEY_BYTES`, `ARGUMENTS`, `PAGE_BYTES` and `WHEEL_LIMIT`;
  `PointerPhase`, `Input` (a key, the held roles, a pointer phase, wheel
  travel, a resize, focus, a tick) and `Outcome` with its `word`; `Binding`, one
  row of a consumer's action table, with `check`, `bound` and `help`; the
  `Controller` trait (`bindings`, `action`, `input`, `state`,
  `compose`, `request`); `VERBS` and `request`, the generic router;
  `Payload`, the worker's request type for a driven consumer; `text`,
  the read-back of a composition's draw stream; `paint` and the `Frame`
  it returns with its `ppm`; and `fnv1a64`, the frame digest.
- `clipboard`: `OwnedText`, immutable budget-owned UTF-8 text, and
  `TextError` (`TooLong`, `Resource`); `MAX_BYTES`, the text ceiling either way, and
  `MAX_IMAGE_BYTES`, a picture paste's; `Outgoing` (`begin` over the
  send's right, `step`, `expired`, `cancel`), the bounded nonblocking
  writer of an offered text, which owns the right's status flags for the
  transfer and restores them; and `Incoming` (`begin`, `begin_image`,
  `step`, `expired`, `finish`, `finish_bytes`), the bounded reader of
  the selection's text, or its picture, over a private socket pair,
  handing it on whole at EOF, text as UTF-8. Both take the caller's
  clock in milliseconds, keep a five-second deadline from `begin` and
  make at most four attempts a step, of 16 KiB, or 256 KiB for a picture
  so its larger budget arrives in the same deadline; a failure is
  terminal. They are transport owners over the raw module's pinned
  `fcntl` status commands (`unsafe/td-ui.md`), not clipboard ownership,
  which is the client's.
- `window`: `DEFAULT_WIDTH` and `DEFAULT_HEIGHT`; `Flow`;
  `PointerPhase`, the driven seam's, re-exported; `Input<'a>`, the
  vocabulary a widget program reads, `Paste` and `PasteImage` among it;
  `Refusal`, why a copy or paste was not made (`NoDevice`, `NoFocus`,
  `NoSerial`, `Sending`, `Pasting`, `NoSelection`, `NoImage`, `TooLong`,
  `NoEndpoint`, `UnsupportedOwnership`), with its `Display`; the `Clipboard` trait (`available`,
  `has_text`, `pasting`, `copy`, `copy_owned`, `paste`, and `has_image` and
  `paste_image`, which default to none and a `NoImage` refusal), what a
  handler reaches with each input, `WindowClipboard<'w>`, the window's,
  and `NoClipboard`, which refuses everything, for a test or a headless
  run; the `Handler` trait (`app_id`, `title`, `input` with a clipboard,
  `poll`, `wait_ms`, `needs_redraw`, `paint`, `notice`, `motion`,
  `middle`, a middle-button press, doing nothing by default,
  `take_withdrawal`, `take_scrub`, `keys`, `take_show_keys`, `retry_live_pool_writes`,
  `frame_submitted`); `Object`,
  the empty tag; `Window<'h, H>` (`new`, `with_typeface`, `with_prose`,
  `with_theme_file`, `theme`, `help`, `handler`, `handler_mut`,
  `surface`), the `App` over a handler it borrows; and `run` with an
  optional `Typeface`, which reads the program's theme file, and
  `run_with_prose`, the same with optional `prose::Faces`, under
  "Widget window" below.
- The editor core, under "Editor core" below: `editor_text`, the text
  bounds and lossless codec; `editor_model`, the `Editor` with its
  documents, transactions and `RevisionPoint`s; `editor_fill`, the fill
  planner; `editor_keys`, the key profiles; `editor_layout`, the
  visual-row map and viewport; `editor_clipboard`, the bounded capture
  and paste; `editor_dialog`, the permits (`Discard`, `Reload`) and the
  conflict and close flows; `editor`, the `Controller` (`default` for a
  window, `pane` for an embedded pane) with its `Event` and `Outcome`;
  `editor_render`, the `Geometry` and the `Scene` that implements
  `Composition`, whose `placeholder` is a hint drawn where the text
  would start while the active document is empty, in `LINE_NUMBER` on
  paper, on its first row, a scalar a cell, control scalars dropped,
  scrolled as the cells are and cut to the columns, under the caret;
  `editor_search`, find's `History`, `Found` and
  `Intent`; and `editor_error`, their `Error` and `Result`.
  `Controller::generation_for_test` is test support, public because a
  consumer's tests are another crate.
- `vt`: `Terminal`, the terminal model with its byte-stream parser (`new`
  and `new_in` at a grid, `feed`, `resize` and `resize_in`, `GridError`,
  the `cell`, `row_text`, `row_text_in`, `cursor` and `mode`
  reads, `drain_replies` one borrowed reply at a time,
  `take_clipboard_write` for the latest bounded OSC 52 write (admission
  belongs to the adapter, per td-term §3), `ring` and
  `take_bell` for the coalesced bell, the history reads and `scrollback`,
  `wrapped`, `primary_wrapped` and `history_wrapped`, which rows an
  autowrap ended, `search`, the nearest match of a query older or newer
  than a `Place` as a `Found`, `title`, the window title OSC 0 or 2
  set, `link`, the URI of an OSC 8 link a cell
  names (`Attributes::link`), `prompt`, the nearest line older or newer
  than one whose row holds a prompt's start (OSC 133;A,
  `Attributes::prompt`), `still_matches`, whether a found match's
  cells and wraps still spell its query, and `mouse`, the pointer
  reporting the child asked for), `Toward`, `Place`, `Found`,
  `MAX_QUERY`, `MouseMode` with `MouseTracking`, `Cell`, `Attributes`
  with its `Underline` style and underline color, `Color`,
  `MAX_DIMENSION`, and `selftest`. Pure; its specification,
  `td-widgets/src/vt_spec.rs`, runs the corpus under `td-widgets/spec/vt`.
- `vt_render`: `Palette` (`pinned`, foot's with its own default ink),
  `Snapshot` (`new` with focus and bell, `with_cursor`, `scrolled_back`,
  `with_selection`, `with_link`, a `Hover` ruled in black or white
  against each cell's ground (`linked`): a `LinkSpan` of a row, or an
  OSC 8 link's id wherever its cells are,
  `with_status`, a line over the row at an `Edge`, its
  reads, `wrapped`, whether a row of the view goes on at the next, and
  `span` and `select`, a pointer gesture's unit at a cell and its
  selection from an anchor to an extent, carried across wraps), `Edge`
  (`Top` or `Bottom`),
  `Unit` (a cell, a word or a row) with `WORD_DELIMITERS`, foot's,
  `Cursor`, `Selection`, `render` of a snapshot into a tight XRGB8888
  surface over the bitmap `font::Font`, `render_with`, the same with an
  optional outline `Face` on that face's cell, `render_changed` with a
  `Drawn`, the same over the frame it last drew, painting only the view
  rows whose cells, hovered links or cursor differ and answering their
  pixel rows, or the whole frame when the surface held none or its
  surface, cell, face (by `id`), palette or grid moved or the bell is
  in this frame or the last. One `Drawn` serves one bitmap font.
  `render_changed_in` admits the flat cell cache and damage bands
  before painting. Refusal invalidates the cache for a full redraw.
  The renderer also exports
  `cell_size` (the cell a
  grid is laid on: the outline face's, else the bitmap font's), `Zoom`
  (an outline face with the sizing it started at, stepped `ZoomTo::In`,
  `Out` or back to `Start` by `ZOOM_STEP`, foot's half a point), `ppm`
  and `from_ppm`,
  `BYTES_PER_PIXEL`, and `selftest`. Pure; its specification,
  `td-widgets/src/vt_render_spec.rs`, checks the goldens under
  `td-widgets/spec/vt_render`.
- `vt_keys`: `action(chord, modes, viewing)`, which routes one chord as the
  keymap spells it to `Action::Bytes` with a bounded `Sequence`,
  `Action::Scroll` with a `Scroll`, or `Action::Silent`; `sequence`, the
  bytes alone; `Modes`; `report`, the pointer's report of a `Pointer`
  (a press, release or motion of a `Button`) at a cell with its
  `PointerModifiers` under a `vt::MouseMode`, a bounded `Report` of at
  most `MAX_REPORT` bytes in X10's or SGR's encoding; `Viewport` with
  `Scrollback`, the scrollback view anchored to a line; `MAX_SEQUENCE`,
  and `selftest`. The whole-or-nothing queue both encoders feed is
  td-pty's `InputQueue`. Pure and keymap-independent: it
  knows chords, never keycodes, and cells, never pixels.
- `vt_terminfo`: `parse` of the capability source into an `Entry` of
  `Capability` values, `compile` to the legacy binary format, `decode` back
  to `Decoded` borrowing its names and string bytes, `entry` (the compiled
  `td-term` entry), their `parse_in`, `compile_in`, `decode_in` and
  `entry_in` variants taking a reservation policy, `EntryError`, `INSTALL_PATH`
  (`share/terminfo/t/td-term`), and `selftest`. Pure.

## Driving

A td program is operated by a person at the keyboard and by an agent
acting for that person, and `applications/accessibility.md` asks that
agents be a first-class consumer rather than a reader of an
accessibility tree bolted on afterwards. The toolkit therefore carries
the driven UI's mechanism, so that every consumer speaks one protocol on
one transport and a consumer adds only its own vocabulary. The shape is
td-editor's, the tree's precedent: a display-independent dispatcher, a
headless replay of it, and a control socket on the live window, all
speaking one envelope. td-editor's CONTROL.md remains the reference for
its own verbs and their admission rules; this section is normative for
what moved here.

The split is fixed. The toolkit owns the wire (frame, envelope, codecs,
response formats and the transport's two error codes), the private
socket publication, the bounded worker and the replay runner. The
consumer owns its request type, parsed behind `Parse` on the worker's
thread; the meaning of every verb; the body of its `state`; and the
decision, per request, whether it reads or acts. The toolkit never
decides that last question: as td-editor separates `response(&Controller)`
from `execute(&mut Controller)`, a consumer answers a reading verb from a
borrow and dispatches an acting verb through the same admission its
keyboard goes through. Reading is the lower authority
(`applications/accessibility.md`); a consumer that wants to grant it
separately does so at its own boundary, not in the toolkit.

### Framing

One frame is a four-byte unsigned big-endian length followed by that many
payload bytes. Length excludes the header and must be 1..=1,048,576 bytes
(`MAX_FRAME`), for requests and responses. There is no newline terminator.
The no_std `td-encoding::frame` codec validates the header in both
directions. `frame_into` writes one complete frame into caller storage.
`append_frame` checks the bound before growing a caller's vector and
returns `limit` on storage refusal. `frame` uses the default allowance.
`Decoder` accumulates one frame, accepts arbitrary fragmentation, and
exposes its payload only after all declared bytes arrive. A zero length
is `protocol`; a length over the ceiling is `limit`. Incomplete `finish`
is `protocol`.

Any decoder refusal permanently poisons it and drops partial payload
storage. More input cannot revive it. Bytes beyond the declared body, if
supplied to that decoder, are refused rather than treated as a second
request. Completion does not prove peer EOF or that no later bytes will
arrive: the worker dispatches at most once per connection and closes it
after the response. `finish` transfers the completed buffer; it performs
no read or EOF check. Empty input chunks make no progress. The decoder
allocates at most one MiB of payload storage, only after validating the
length. The no_std decoder asks its caller for exactly the declared
storage once, on header completion. It accepts a borrowed slice or an
owned buffer. The UI reexports the no_std control codec's `Decoder`,
`frame_into`, `append_frame` and `append_unhex`. Both append operations
restore the original length on error. `push_with` takes a caller-provided
vector and refuses with `limit` if unavailable or the wrong length.
`push` uses a fallible reservation. The full storage is acquired
before body bytes arrive, so the worker budgets each admitted connection
against that one-MiB allocation, not against bytes received so far.

### Envelope and responses

Payloads are ASCII tab-separated records: `1 ID NAME ARGS...` with literal
Tab separators. Literal control bytes other than Tab, DEL and non-ASCII
bytes are refused. The no_std `td-encoding::control` module owns the
scalar grammar and the transport's error codes. Its driven parser enforces the
wheel magnitude bound. `td-widgets::control` exposes the scalar grammar.
`decimal` fields contain one or more digits only:
leading zeros are accepted; signs, spaces, exponents and overflow are
refused. IDs fit `u64`; `size` additionally fits the host's `usize`;
`boolean` is `0` or `1`. Byte strings are lowercase `hex`, two digits per
byte, the empty string spelled `-`. The no_std field encoder `hex_into`
checks the field ceiling and output length before writing. A literal
hyphen is `2d`. `unhex_into` decodes the same field
into caller storage and returns `protocol` if the bytes do not fit.
Owned `unhex` and `append_unhex` use the no_std `unhex_len` check to
reject malformed fields before reserving storage. Refused growth
returns `limit` and preserves any earlier bytes.
`td-encoding::control::envelope` validates the version, the ID and the
presence of a name. Its `envelope_as` maps errors into the consumer’s
type and keeps the recovered ID. `respond_into` clears the prior line,
calls the consumer only after envelope validation and replaces partial
output on error with a refusal under that ID. The UI reexports
`envelope_as` as `envelope` and exposes `respond_into`,
along with the no_std `Parse` trait and `Refusal`. The consumer
receives the borrowed name with the
remaining fields as a bounded iterator, never a vector proportional to
the Tab bytes in an untrusted payload; unknown names, missing or extra
fields and argument grammar are the consumer's `protocol` refusals.

A success is `1 ID ok BODY`. The no_std codec owns fixed and growable
success writers, reexported by the UI. The formatter writes the body
directly after the prefix. Its `success_len` counts the whole line in
bytes. For a repeatable formatted body, `append_display_ok` uses
`Success::measure` to keep short lines in caller scratch and count
longer ones for a second pass without further growth. Both paths leave
the transport to enforce the frame limit.
`append_ok` reserves the exact size once and preserves prior text on
refusal. `ok` returns the owned line or an empty result that fails
framing if storage runs out. `ok_into` borrows caller storage.
Formatting failure can leave a prefix there.
The frame encoder checks the final size. The UI reexports the no_std
`td_encoding::control::Reply` writer. It appends formatted
fields to caller storage under a reservation allowance and a byte
ceiling of at most `MAX_FRAME`, counting any prior bytes. `success`
restores the original length on a returned error. Reserved capacity
remains reusable. `reserved` checks the byte ceiling and reserves a
whole group before calling its body. That writer cannot grow storage or
exceed the group size. Failure discards the group's bytes. A caller
that changes state must cover all possible replies in the reservation,
since rollback applies only to the bytes. `HexField` streams bytes
through the no_std formatter. `TextField` writes a formatted value
with one space per control character or per Tab and newline, according
to the consumer's field grammar. Field separators stay outside it.
A consumer with asynchronous jobs can reply `1 ID pending JOB` on
admission. The no_std `Pending` formatter takes the request and job IDs
as unsigned 64-bit integers. `MAX_PENDING` covers both at full width.
An error is `1 ID error CODE HEX`
(`Refusal::response`), the diagnostic being the code's own ASCII bytes
in hex. A code is one to 32 bytes of lowercase ASCII letters, digits and
hyphens (`valid_code`), since it stands unquoted in the tab-separated
line. The no_std formatter serves both paths. `Refusal::response_into`
checks the code before writing into caller storage. The worker uses
this path with `MAX_REFUSAL` bytes. The owned `response` renders any
code, so consumers pin the grammar in their own tests. `append_response`
reports failed growth without changing earlier text. `response_in`
reuses a caller's buffer, replacing its contents. If the owned API
cannot allocate even the diagnostic, it returns an empty string. The
transport refuses to frame it and closes without a reply. Replay returns
`ErrorKind::Other` without boxing a diagnostic for an empty reply.
The toolkit renders success, error and optional pending lines. Each
consumer decides whether it offers asynchronous jobs and may define
further status words in the same position.
A recoverable request ID is echoed even if the name is missing or
later arguments are invalid; failures before a valid ID is parsed use
zero, so frame-size, ASCII and version checks precede ID parsing. Zero is
also a valid caller ID and carries no authorization meaning. The
transport's own codes are `protocol` and `limit`; a consumer's `Error`
maps them into its own type (`From<control::Error>`) and gives its codes
through `ErrorCode`, so one `Refusal<E>` renders every refusal, the
worker's included.

### Private socket publication

`control_socket::Socket::bind` opens a Linux Unix-domain listener only when
explicitly called. It does not accept a CLI option, create a worker, decode
a request, read consumer state or send a response. `accept` and each
accepted stream are nonblocking; connection limits, deadlines,
cancellation and turn-loop integration are the worker's and the
consumer's. No raw syscall surface or dependency is used: the filesystem
operations use safe `std` and procfs, which must be mounted at `/proc`.
Like the transport beneath `wayland`, the crate's raw guard requires
Linux x86-64 at compile time; these open flags name that ABI, not all
Unix platforms or Linux architectures.

The socket pathname must be absolute, non-NUL and at most 107 bytes, with
a nonempty basename of at most 80 bytes. Trailing slash, `.`/`..`
basenames and parent `..` traversal are refused. Interior `.` and
repeated separators have ordinary `Path` normalization; there is no shell
expansion or canonicalization through symlinks. Non-UTF-8 names remain
literal OS bytes. The basename cap keeps the internal descriptor-relative
bind name within Linux's pathname socket limit independently of the
current descriptor number. The no_std `control_socket::socket_name`
borrows the basename. `DescriptorPath` writes the descriptor number and
optional component into inline storage. The host retains the bound
path beside its open parent for identity checks and cleanup.

The final parent must already exist, belong to the calling UID and have
mode exactly 0700, including no special bits. The binder neither creates
nor chmods directories. Every ancestor, including root, must be owned by
root or the caller and must not be group/other-writable unless sticky.
This admits ordinary `/tmp` while protecting caller/root-owned path
components from rename by another UID. An otherwise private parent
inside a non-sticky shared writable ancestor is refused.

Ownership is interpreted in the consumer's current user namespace.
Unmapped ancestor owners are not trusted: the overflow UID (commonly
65534) is not an alias for root. A rootless container must provide a
path whose complete ancestry satisfies these checks; the optional
endpoint otherwise refuses. Before walking the path, the binder reads
`/proc/sys/kernel/overflowuid` with an 11-byte limit plus one byte for
overflow detection, requiring a decimal `u32` with at most one final LF;
missing, malformed or oversized data refuses publication. If the
configured overflow value equals the caller UID or zero, it refuses:
otherwise an unmapped owner could be numerically indistinguishable from a
trusted owner. This includes callers legitimately mapped to the overflow
number; the binder cannot distinguish the two cases from stat ownership.
No fixed overflow number is assumed and no sysctl is changed. Concurrent
changes to that global sysctl require the already-excluded privileged
host authority. Linux's [user namespace
contract](https://man7.org/linux/man-pages/man7/user_namespaces.7.html)
specifies this substitution for stat and process-status ownership. The
predicate is never relaxed on environment variables or test execution.
The crate declares `trusted-test-root = true` in its gate metadata: the
gate's derived test commands then set the variable the capped runner
consumes to run each test binary under a private caller-owned root with
its own `/tmp`, so the fixtures' ancestry is trusted inside the gate's
namespace, where the host's root otherwise appears as the unmapped
overflow UID and publication refuses (TESTING.md, "Trusted filesystem
roots for permission tests"). That is a test environment, not a
production admission; the socket module reads no such variable and its
confinement test pins that.

The no_std `td_widgets::control_socket` parses both records from byte
slices and rejects overflow aliases. The first failure determines the
error. Bad syntax or a first UID outside the u32 range gives invalid
input. A later decimal UID differing from the first, even above that
range, or an ambiguous owner gives permission denied.
The host reserves one status buffer through td-alloc and holds the
overflow UID in a fixed 12-byte buffer. Short reads continue until
EOF or the first excess byte. The bounded `/proc/self/status` read
(64 KiB plus one byte) must have exactly one `Uid:` record with four
equal representable `u32` values, real, effective, saved and filesystem.
Missing/duplicate/malformed/mixed records refuse. UID zero is allowed
when all slots agree; this is not a sandbox for root. Environment
variables are never evidence of identity.

The binder walks directory components from an opened root using `O_PATH
| O_DIRECTORY | O_NOFOLLOW`, one component at a time through
`/proc/self/fd/N`. These kernel descriptor links are intentional; no
user-supplied symlink component is followed. It retains the final
directory descriptor and binds through its pinned descriptor path rather
than reopening the user's absolute path. Every existing final name is
refused without connecting to it: regular files, directories, symlinks,
live listeners and stale sockets all remain untouched. A concurrent
binder is still subject to the kernel's exclusive pathname creation.
Socket address diagnostics report the internal `/proc/self/fd/N/name`
bind address, not the requested pathname. A peer must connect using the
requested path it was given, not reuse `peer_addr` as a path in its own
descriptor table. Callers retain the requested path for diagnostics; the
guard does not store another copy.

Binding briefly creates a listening socket with umask-derived permissions
before mode 0600 is set. The already-private parent contains that
interval to the same caller/root trust boundary; changing process-global
umask would race unrelated file operations and is not used.

The binder opens the new filesystem socket inode with `O_PATH |
O_NOFOLLOW`, requires a socket owned by the caller, and pins that
descriptor too. It sets mode 0600 through its kernel descriptor path and
reads back mode/owner, then rewalks the visible parent, rechecking trust,
private mode and identity, and verifies the named socket still matches
the pinned inode. This catches parent/name changes during publication.
The filesystem socket inode is distinct from the listener's socket
descriptor inode; cleanup pins the former.

Explicit `close` makes one checked cleanup attempt and reports errors.
Drop attempts the same cleanup best-effort. Before unlinking the original
basename inside the pinned parent, cleanup requires socket type and
matching device/inode. A missing name is already clean only after
rechecking that the procfs parent descriptor path remains accessible;
this is an accessibility check, not detection of a renamed or removed
parent. A real procfs link still addresses that pinned inode after either
operation. This also handles a name removed between the identity check
and unlink. A replacement file/socket is left alone. Renaming the parent
does not redirect cleanup into a replacement directory. Keeping the
socket inode open prevents inode-number reuse from fooling the
comparison. If binding succeeds but inode ownership cannot be
established, the binder does not unlink an unverified name; a stale
endpoint may remain for caller inspection. Later setup failures attempt
normal checked cleanup.

Identity checks and pathname operations are separate kernel operations,
not an atomic compare-and-unlink primitive. These rules protect against
other UIDs under the admitted permissions; they are not isolation from
root or another process running as the same UID. Such a process can race
bind-to-pin or check-to-unlink, rename names, or change permissions, and
already has the endpoint's authority. The consumer must keep this path
private. Sharing it across a jail boundary remains a separate explicit
grant.

### Bounded worker

`control_worker::Worker::start` takes an already admitted `Socket`. One
thread, named `td-ui-control`, owns the listener and every accepted
connection; no socket I/O occurs in `try_request` or `Job::respond`. The
thread holds no consumer state and no lock on it: the one thing it knows of
the consumer is the request type `R: Parse`, whose `parse_owned` it runs on each
complete payload. The consumer's turn loop owns dispatch and command-line
opt-in.

The no_std `Connections` table holds eight inline slots (`CONNECTIONS`).
Each turn fills vacancies until the listener would block, then steps
every occupant once in acceptance order. A vacated slot becomes available
on the next turn. When all slots are occupied, further clients stay in the kernel listener backlog;
no descriptors, threads or request allocations are created for them. No
backlog connection deadline or backlog size is promised. The five-second
whole-request deadline starts when the worker accepts, never renews on
progress, and includes header, body, queue/response time and output. At
or after expiry the connection closes silently. Every loop checks each
live connection, allowing at most one 16-KiB read or write for it, then
parks for at most ten milliseconds with live connections, or 100
milliseconds when idle. Replies, abandoned jobs and shutdown unpark the
worker early. A ready reply attempts its first write in the same step; a
refusal after a read waits until the next step to preserve the I/O
bound. This paces output near 1.6 MiB/s per connection. With full
writes and no scheduling delays, a one-MiB payload and its header
take 65 steps. A 512-KiB text page with its envelope and header
takes 33 steps.
Idle polling trades up to 100 milliseconds of acceptance latency for
fewer wakeups; blocking accept would require a separate reliable shutdown
wakeup. Scheduling delay and kernel execution are not hard real-time
guarantees; the worker never deliberately blocks on socket I/O.

The endpoint is not an availability boundary against the same UID or
root. Such a process can continually occupy all eight slots, keeping
legitimate clients in the backlog. Deadlines bound each admitted
connection, not a peer's share of future admissions. A full consumer
queue closes without an error frame.

The no_std `td_encoding::control::worker::Session` advances one
connection at a time. The worker checks the deadline before each step
and supplies nonblocking read, storage, queue, response and write
callbacks. A session owns its decoder, then one response handle, then
one output cursor. Once closed it cannot resume or invoke a callback.
One complete request dispatches at most once, without requiring write
EOF. The shared decoder rejects zero/oversized frames and extra bytes
delivered in the same read. After completion no further request bytes
are read: later bytes never execute a second command. A premature EOF or
decoder refusal queues a framed error with ID zero; a parse refusal uses
its recovered ID and the consumer's code. Transport failures, deadline
expiry or a full consumer queue close the connection without a
guaranteed error frame. Successful output closes after its one complete
frame, without waiting for the peer to close.

The worker's stop flag and each connection's liveness token share a
fallible td-alloc budget with no additional byte cap. A token stays
charged until both the connection and any job release it. Refusing a
token closes that incoming stream and pauses acceptance for this turn.
Existing connections still advance. The thread and channel internals
remain host allocations.

Eight typed jobs fit in the consumer's queue; submission is nonblocking
and a full/disconnected queue closes that connection. Each job has a
one-element response channel and a liveness token combining the
acceptance deadline and connection lifetime. The no_std
`td_widgets::control_worker` owns the per-poll receive bound and the
liveness checks around dispatch. Its `Live` token compares caller
timestamps with the original deadline and records cancellation. It
also drives the connection turns with caller scratch, choosing the
busy or idle interval after each pass. It drops clients on shutdown
or listener failure and admits borrowed replies before queuing them.
The host supplies the queue, clock and consumer callbacks. `try_request` never waits
and makes at most eight receives per call, returning the first live job.
After eight expired entries it returns no job; remaining arrivals or
worker disconnection are observed on a later poll. A disconnected worker
reports an error once that bounded expired prefix has been drained.
Dropping a job without a response disconnects its response channel
before waking the worker to close the client.

The consumer answers through `Job::respond_with`, which checks liveness
before passing the borrowed request to the consumer's handler; the
handler applies the consumer's own admission and returns one payload.
After dispatch, `respond_with` checks liveness again and validates the
length. The no_std codec's `OwnedFrame` keeps the payload beside its
header. A vector whose capacity exceeds one MiB goes through the same
bounded copy path as borrowed bytes from `Job::respond`. The worker
queues the frame and writes the header and body
in a single vectored operation while header bytes remain. The no_std
`td_encoding::control::worker::Output` tracks the total sent across
both slices and limits each attempt to 16 KiB. Zero progress or an
impossible count closes the connection. Success means queued. The worker
does not validate the handler's response fields. A disconnected or
expired job returns false; an invalid payload size returns the shared
frame error. Closing a connection cancels its queued/held job; a deadline
never reserves a consumer snapshot. This transport API does not replace
the consumer's live admission of a request against its state.

Request payload allocation is at most one MiB per reading connection.
`start_with_storage` accepts a nonblocking buffer provider independent
of consumer state. It runs once per valid header on the worker thread.
The vector must have exactly the declared length and capacity at most
one MiB. Missing or unsuitable storage yields a `limit` refusal with ID
zero before parsing. `start` supplies fallibly allocated buffers.
The worker formats refusals inline in at most 130 framed bytes, enough
for a decimal u64 ID, a 32-byte code and its hex diagnostic. This path
requires no heap storage even when request allocation fails.
What a parsed `R` retains is the consumer's contract (td-editor's holds a
fixed-size descriptor plus at most 256 KiB of decoded text). The worker
passes the completed buffer to `Parse::parse_owned`. Its default borrows
it for `parse` and drops it before queuing the job. Driven `Payload`
checks the same envelope and argument count and moves the bytes into
the job without copying. Each response channel/connection owns at most
one framed reply of one MiB plus four bytes. A reply may briefly
coexist with its original
request allocation during handoff; there are at most eight such
connections and eight queued jobs. One reusable 16-KiB scratch buffer
serves the thread. These bounds exclude consumer-owned response inputs
and retained jobs, allocator overhead and kernel socket buffers; there is
no unbounded worker byte queue. A job's debug output is its request's;
a consumer whose requests carry text redacts it there.

Explicit `close` and Drop set the stop flag, unpark and join the worker.
When the worker observes the stop flag, it makes one last nonblocking
output attempt per live connection under the same deadline and 16 KiB
limit. This lets a queued quit reply leave with the window. It accepts
no more clients, reads no requests and never waits for an answer or a
writable socket on this turn. Delivery remains best-effort.
It then invalidates all live jobs, closes clients, and uses the socket's
checked cleanup. Explicit close reports worker/cleanup failure; Drop is
best-effort. No detached thread survives a completed join. Interrupted or
aborted accepts and temporary descriptor/memory/buffer exhaustion retry
after the normal park; other listener errors stop the worker and socket
Drop attempts cleanup. A deadline representation overflow also stops it
rather than accepting without a deadline. Shutdown is not a wall-clock
promise about filesystem operations or host scheduling.

### Replay runner

`replay::run` reads consecutive frames from a reader until EOF and writes
one framed reply per frame, produced by the consumer's handler, to a
writer, flushing after each. The UI retries interrupted reads and gives
`td_encoding::control::replay::run_in` a reader and a response callback.
This no_std loop requests only the remaining bytes in the current header
or body and finishes the response before reading another header. It uses
`read_in` to validate the length and check admission before growing the
caller's scratch. On refusal the body is unread and the handler is skipped.
Only complete reads reach the handler. `run` supplies one vector per session.
`run_reusing_in` takes both buffers and a caller allowance for input
growth. `run_reusing` supplies the default allowance. Input refusal
leaves the last reply untouched. For each complete request the codec's
`reply_in` clears the reply before calling the handler, which controls
reply growth. The no_std codec's `frame_parts` checks the reply length
and returns a header and the borrowed bytes for separate writes.
The codec's `write_reply` checks the pair, advances by each reported
count and flushes only after both parts finish. The host retries
interrupted writes. Zero or excessive progress ends the session.
The worker's `OwnedFrame` uses the same check before retaining a reply.
EOF between frames ends the session
normally; a partial header, a zero or over-ceiling length, a short body
or a reply the frame encoder refuses is an error that ends it. The runner
owns no state and no descriptor: a consumer's `--replay` hands it its
stdin and stdout and a closure over its own headless session, so the
same parser and dispatcher answer both the socket and the replay.

### The semantic seam

`driven` is the half a consumer implements once so an agent or a test can
operate it without a protocol of its own; td-photo consumes it first. A consumer
gives a `Controller`: `bindings`, its closed action table; `action`, applying a
named action with the fields the request carried; `input`, delivering one
semantic `Input` (a key chord, the roles held with no key under them, a pointer
phase at a pixel position, wheel rows and columns, a resize, focus, a tick)
through the same key and pointer paths its window uses; `state`, the
tab-separated body of its facts; `compose`, one
reading of what the window shows now, building a scene that borrows its model
per request if that is how it draws; and `request`, its own verbs beyond the
generic set, `protocol` by default. Its `Error` maps the transport's two in and
gives its codes out through `ErrorCode`, as for the transport. td-editor keeps
its own `Event`, whose tab and revision fences are its admission contract, and
does not adopt the seam; td-setup and td-portal adopt it when their pages need
driving.

The action table is `Binding` rows: the name `action` takes, the chord
the consumer's keyboard binds by default, the argument shape and a help
line. `check` holds a table to its grammar (names in the code grammar and
unique, chords unique and within the key bound, shapes and help printable
ASCII, help present). A consumer pins its table with it. The no_std
`td_encoding::control::actions` module owns the rows, the chord rules
shared with key input, the first `BindingError` and the `bound` lookup.
`driven` reexports the table API, including `help`. Its borrowed
`Display` writes aligned rows directly to the consumer's
`--help actions` output, padding by Unicode scalar count.

`request` and the socket worker both use `Envelope::arguments_into`
with eight borrowed field slots. Empty fields count toward that bound.
After envelope validation, `td_encoding::control::driven::parse` turns
the verb and fields into a borrowed `Request` in no_std. This checks
generic syntax and wire limits. The no_std router checks action names
against the target's bindings and asks the UI adapter to validate
resize against the raster limits. It then reserves outcome storage
before delivering an action or input. The adapter implements the
codec's `Target` over the consumer's `Controller`. Consumer-specific
verbs borrow their arguments unchanged.
`request` routes one payload and answers as `control` frames it.
`request_into` replaces a caller's reply, reusing its capacity for every
verb and for refusals. `Scratch::request_into` also retains the text
and frame buffers across requests in a session. The no_std parser groups
`text`, `frame` and `frame-page` as `Capture`. Each valid capture
borrows the controller for one fresh composition. The codec checks a page
offset against the resulting frame. Only growth consumes a reservation. Dropping the
scratch releases its capacity. The no_std codec supplies `StateReply`,
`StateWriter`, `CustomReply` and the action listing writer. Known
lengths and measured bodies share one reservation for prefix and
body. Field spaces below denote literal Tabs.

- `1 ID state`: the consumer sends tab-separated facts through a
  `StateReply` into the caller's storage. For a repeatable body,
  `send` measures the complete line and reserves at most once through
  `reply_reservations`. A consumer that borrows its allowance from the
  model can use `stream_in` to write fallible fields once in order.
  Refusal restores the prior text. Transport framing checks size.
- `1 ID actions`: `N`, then per action its name and, each in hex with
  `-` for none, its chord, argument shape and help. The router sizes
  the line first and reserves once through `Controller::reply_reservations`.
  This allowance defaults to unlimited attempts. The no_std `Listing`
  counts the body bytes and streams each hex field into that reservation
  in fixed-size chunks.
- `1 ID action NAME ARGS...`: NAME must be in the table, else
  `protocol`; the consumer's `action` judges the fields; the reply is the
  outcome word, `changed`, `ignored` or `quit`.
- `1 ID key HEX_CHORD`: the chord, 1 to 32 bytes of UTF-8 without control
  characters. The router decodes it into a 32-byte stack buffer and lends
  the chord to `input`, which returns the outcome word.
- `1 ID held PREFIX`: the roles held as `Held::prefix` writes them
  (`C-M-S-` in that order, `-` for none), through `input`; the outcome
  word. It is what the keyboard reports on a modifier change with no key
  under it, so a consumer's hints can be driven.
- `1 ID pointer PHASE X Y`: `press`, `move` or `release` at pixel X, Y,
  each a `u32`; the outcome word.
- `1 ID wheel ROWS COLUMNS`: signed whole cells, magnitude at most
  16,777,216; the outcome word.
- `1 ID resize W H SCALE`: refused as the raster's `Scale` and `Surface`
  would refuse it, before the consumer sees it; the outcome word.
- `1 ID focus 0|1` and `1 ID tick MS`: the outcome word.
- `1 ID text`: `ROWS COLUMNS HEX_TEXT`: the cell grid's rows and columns
  and the read-back below, of at most ROWS lines, a prose line up to
  twice COLUMNS scalars; a reply past the frame closes the connection
  unanswered, as any oversized reply does.
- `1 ID frame`: `W H SCALE DIGEST`, the FNV-1a 64 of the frame's RGB rows
  in hex. The controller admits the pixel buffer and one complete reply.
  The no_std codec supplies the digest and the `FrameDigest` spelling.
  The UI supplies one `RgbFrame` for either frame verb. The no_std
  `FrameRequest` checks the packed length before hashing or slicing,
  and appends the digest through the stack-backed success writer.
- `1 ID frame-page OFFSET LIMIT`: `W H OFFSET HEX_BYTES` of the RGB rows,
  LIMIT 1 to 256 KiB (`PAGE_BYTES`), an offset past the end `protocol`.
  The controller admits the pixel buffer and one complete page reply. An empty
  page at the end carries the same dash as other empty byte fields.
  The no_std `Readback::reply` sizes the complete line from the
  dimensions and input byte count. `ReadbackReply` writes to a fixed
  buffer or appends the line to a caller's string with at most one
  reservation. It encodes RGB bytes or UTF-8 scalars directly into
  the destination. Refusal or iterator unwind preserves prior text.
  The transport checks size.
- A generic verb (`VERBS`) with fields it does not take: `protocol`,
  at the router. Anything else reaches the consumer's `request` with
  a `CustomReply`. The consumer validates its arguments, then sends
  its repeatable result under its own reservation allowance. For a
  fixed sequence of literal and hex fields, `send_fields` sizes the
  line from borrowed lengths and encodes once into that reservation.
  The consumer owns the grammar of literal text. A verb with effects
  must admit the reply before committing them. Refused
  growth leaves the prior text intact and returns `limit`.

The reading verbs borrow the controller. For `action`, `key`, `held`,
`pointer`, `wheel`, `resize`, `focus` and `tick`, the router checks the
wire fields and uses the no_std `OutcomeReply::reserve` to admit
a complete outcome line through `reply_reservations` before calling
the consumer. The reservation borrows only the destination. Sending
the outcome permits no further growth. Admission refusal
selects `limit` without dispatch. As with other owned refusals, delivery
requires storage for the diagnostic. Action-specific arguments and state
admission remain the consumer's responsibility
(`applications/accessibility.md`). The digest is an equality witness for
tests and agents, not a hash for anything adversarial; a frame of any
size crosses the wire in pages under the frame ceiling, and `paint`
repaints per request, so the pages of one frame are consistent only
while the consumer's state is.

A socket consumer runs `Worker<Payload>`. The no_std codec's `Payload`
adopts the received vector through `Parse::parse_owned`. It validates the
envelope and the field count on the worker's thread, so a malformed frame is
refused there as the transport promises, and the turn answers each job with
`request` over the payload's bytes, where the verb and its fields are judged
against the consumer. A replay can hand each frame's payload to
`request_into` with a single buffer for the session. `quit` is
reported, not acted on: the runner keeps answering and a window closes on its
own terms, so a consumer tracks its own quit.

`text` reads the composition's draw stream onto the surface's cell grid at its
scale: each glyph lands in the cell its origin names (an origin off the grid, a
glyph straddling the top or left edge included, names none), a later draw over
an earlier one, a fill clearing every cell it wholly covers, so an opaque panel
hides what it paints over, a glyph whose clip excludes it wholly absent, a
mark (a hint's pixels, not text the window shows) passed over; rows
are trimmed on the right and trailing blank rows dropped, so the text has at
most ROWS lines. The no_std `td_draw::readback::Grid` sets the geometry
and lends the trimmed text, including exact-size UTF-8 output to caller storage.
Its reader clears the active caller buffers and records clipped draws in stream order.
Headless callers can pass the composition, both grids and proportional-glyph
scratch to `readback::read_into`. It emits the scene once and returns text
borrowing only the cell grid. Short prose storage returns `limit`.
For variable amounts of prose, the no_std `Reader::read_with` fills
caller slots and asks the caller to append only when those slots run
out. `td_draw::readback::TextScratch`, reexported by `driven`, retains
both grids and the glyph slots in td-std vectors. Each read overwrites
the active prefixes and ignores unused slots. The controller supplies
the reservation policy for scratch and result through
`compose_with_reservations`.
The hosted text API returns UTF-8. The wire verb writes each scalar as hex
into one complete reply allocation. The default allows unlimited attempts. A refused
growth returns `limit` for the whole request.

The no_std reader places proportional runs after the stream ends.
A proportional glyph (a `GlyphStyle` family other than `Cell`) stands
at a pixel, not a cell, so it is read once the stream ends, each grid
cell keeping the stream place of the last cell glyph or paint there:
- Glyphs whose estimated baselines (top plus their size's em) lie
  within a third of an em of the one before form one line, so text of
  several sizes on a baseline reads together. A line takes its highest
  top's grid row, or the row after the line above it, never sharing
  one; a prose row taller than a cell may leave an empty row after it.
  Lines are ordered across the whole surface, so lines closer than a
  cell, or two prose columns side by side whose lines alternate, drift
  down a row each and may pass the last row, unread.
- Along a line by pixel, a glyph within an em and a half of the one
  before continues its run, a scalar a cell after it; another starts a
  run in the cell its origin names, or after what the line has read.
- Paint drawn after a run's last glyph is over it (its own grounds and
  lines, between its glyphs, are not): a glyph whose cell that paint
  holds is not read, its run going on at its own column. A scalar read
  past its own cell, bound for one later cell text holds, reads in the
  first one after it. One later paint only cleared takes it while none
  of the run is hidden, so a line reads whole past a scrollbar's thumb
  in its gutter; a run partly under a panel passes over every cell
  later paint holds, the panel's and any other, reading on after it. A run ending just short of a panel
  may still read its last scalars into the panel's blank cells, never
  over its text: a space drawn as a cell glyph is text, a cell only a
  fill painted is not. A panel's edge within a cell holds no cell, as
  without prose.
A line so reads as its text, a scalar a cell, and may run past
COLUMNS, to twice them, rather than lose its end. It assumes the
consumer draws a glyph for each scalar, spaces included, as `prose`'s
`draw` and the message list do; words drawn without their spaces read
run together, two texts closer than an em and a half as one, and prose
drawn over prose on about its baseline interleaves with it.
Columns of prose do not line up with the pixels it stands at.

That is the accessibility question answered at the seam the
toolkit already has: every widget emits its text as Unicode scalars, so nothing
is retyped for the agent. `paint_in` takes the controller's reservation
allowance for one XRGB pixel buffer. `XrgbBuffer::capture_rgb` borrows
the embedded cell rows from `pinned_face`, which parses the bitmap
face once per process. The no_std `td-widgets::driven` controller and
request dispatcher accept a font provider. The toolkit binds it to that
cache for frame requests alone. `driven::FrameScratch` supplies the face to
`td_draw::FrameScratch` after surface validation. The no_std buffer
clears the active pixels before each capture and lends tight RGB rows
packed in place. Only growth needs admission. `paint_in` hands the buffer
to a `Frame` that owns the rows and surface. Its `ppm` copies the binary
image, returning empty on allocation failure. `ppm_in` validates and
copies the frame into one admitted buffer, leaving it available to
retry. `raster::rgb_in` likewise admits tight rows after checking the
XRGB source and stride. `into_ppm_in` consumes the frame. It uses the no_std surface's
`prepend_ppm_header_in` to validate the tight RGB rows and insert the P6
header, reserving through the caller only when needed.
The disk usage, software and mixer previews consume their frames. `paint`
supplies the default allowance.
td-setup adopts its painted XRGB allocation with `Frame::from_xrgb`
and converts it to an owned PPM in place. The editor, photo and task manager
previews use `XrgbBuffer::ppm_parts`. Each application writes the P6 header from stack scratch
and the packed RGB body from the original XRGB storage.

## Invariants

- Pure modules read no environment, clock, descriptor or filesystem.
  Adapters pass explicit ticks in milliseconds and explicit byte inputs.
  Outside the pure set are `notices` (three `include_str!` constants,
  one literal, and nothing else), the transport pair `wayland` and
  `sys`, which own the stream, its deadlines and the pool files in the
  directory a consumer names, `client`, whose `run` reads the monotonic
  clock for the consumer's ticks and whose buffers are those pool files,
  and the three driving adapters: `control_socket`, which owns the
  listener it binds and reads procfs for the caller's identity;
  `control_worker`, which owns its thread and reads the monotonic clock
  for its deadlines; and `replay`, which reads and writes only the
  streams it is handed; the widget window `window`, whose `Window::new`
  reads the embedded face, whose loop is `client::run`, and whose `run`
  reads and, on its chord, writes the program's theme file through
  `theme_file`; `open`, which reads `BROWSER`, starts the browser as a
  child process with its streams closed and reaps it on a thread of its
  own; `viewer`, which reads whether `WAYLAND_SOCKET` is set and its
  program's own file's path and starts td-pdf-view as `open` starts a
  browser;
  `face_file`, which reads `HOME`, `XDG_DATA_HOME` and
  `XDG_DATA_DIRS` for the places it searches, lists directories within
  its depth and entry bounds to find the outline face, and reads one of
  its files, a regular file within the reader's bound, checked before it
  is opened and again on the open file, which it opens without waiting,
  writing nothing; `pinned_face`, which reads only through it;
  `theme_file`, which reads `XDG_CONFIG_HOME` and `HOME` for the theme
  file's path, reads that one file under the same checks to
  `MAX_FILE_BYTES`, and replaces it by making its directory (0700),
  try-locking it and renaming a private (0600) sibling over the file.
  `xdg`'s `from_env` reads one base
  directory's variable and `HOME`. Apart from `open`'s `BROWSER`,
  `viewer`'s `WAYLAND_SOCKET` and program path,
  `face_file`'s three directory values, `theme_file`'s two and `xdg`'s
  two they read no environment variable, taking the display values,
  the socket path, the face setting and a child's whole environment as
  explicit arguments. The terminal's pure modules are `vt`, `vt_render`,
  `vt_terminfo` and `vt_keys`: bytes, sizes, chords and snapshots in;
  cells, replies, pixels and byte sequences out.
- `control` and `driven` are pure: the frame, envelope and codecs touch
  no descriptor, and the seam reads only the composition it is handed
  and the embedded face. The decoder allocates at most one frame, after
  validating its length, and `frame` checks the ceiling before
  allocating its output; the envelope hands fields on as a bounded
  iterator; the codecs and `ok` allocate in proportion to the caller's
  own input, which the caller budgets (hex-encoding a page allocates
  twice its bytes before `frame` judges the reply). The worker knows the
  consumer only as `R: Parse`; it holds no consumer state, and the one
  parse site is `R::parse_owned`. Whether a parsed request reads or acts is
  the consumer's decision at dispatch, never the transport's.
- The transport: `endpoint` prefers `WAYLAND_SOCKET`, which `connect`
  duplicates close-on-exec rather than adopting, so the borrowed original
  stays open until its owner closes it and the consumer must give the
  transport exclusive use of the stream, whose timeouts are shared;
  otherwise an absolute `WAYLAND_DISPLAY` needs no `XDG_RUNTIME_DIR`, a
  relative one (default `wayland-0`) is joined to an absolute
  `XDG_RUNTIME_DIR`, and an invalid explicit value fails without trying
  another display. The no_std `td_widgets::endpoint` selector accepts
  Unix path bytes, reuses an absolute path or joins a relative path in
  the runtime directory buffer under caller admission.
  `backing_file` creates a pool file with `create_new` and
  mode 0600 in the directory the consumer names, under a checked
  process-local serial. The no_std `endpoint::create_pool_in` limits
  exclusive opens to 64 attempts. It retries only name collisions and
  reuses one pathname allocation sized for the largest serial.
  The no_std residual owner selects the verified file or requests a
  new one and requires a successful unlink before asking the host to
  size the file. An unlink failure returns the residual name and file. The live client and scripted
  peer share the no_std `td-widgets::inbox` queue. It admits the bytes and
  rights of a read together after checking the count against the receive
  buffer. EOF queues nothing and drops any rights that came with it.
  `Inbox::live_in` treats EOF as a disconnect and returns a delay
  only for a blocked direct read. A timeout or interruption ends the
  wait. The client reserves the full byte limit at startup.
  The peer grows its queue on demand and returns the complete
  batch of requests and rights only if every request parsed and all
  output storage was admitted. `Inbox::drain_in` owns the receive buffer
  and stops on a quiet stream or EOF. The host retries interrupted reads
  and converts the rights to files after the batch passes. A refused read drops its new
  rights immediately. The eight-right FIFO owns previously admitted rights
  independently of message boundaries. Overflow, parse failure, protocol
  failure and disconnect require teardown to close the remaining rights.
  `connect` gives a path connection attempt one bounded
  worker under `CONNECT_DEADLINE` and drops any late result; each outgoing
  message has one absolute `WRITE_DEADLINE`, including retries after
  temporary backpressure, capped by the remaining startup deadline while the
  consumer holds one. The no_std `td_widgets::outbox::send` advances the
  byte slice and clears the borrowed right on the first positive write.
  It caps sleeps at the remaining time. The host supplies elapsed time,
  timeout installation, writes and sleep. Socket and wake diagnostics
  report an OS code or error kind under the transport allowance. If the
  diagnostic is refused it is empty.
  The no_std `inbox::Schedule` checks expiry before resetting the idle
  wait each turn and caps each read and write by the remaining startup
  budget. It rejects expiry even for a zero wait. A direct read uses
  the smallest positive timeout for a zero wait, subject to the kernel's
  timer resolution. Only an unpolled read can sleep for the remainder
  of the requested wait after a would-block result. A 16
  KiB read feeds a 128 KiB pending-byte budget and an eight-right FIFO; the
  idle reader waits `IDLE_WAIT` through a socket timeout, or elapsed-time
  backoff for an inherited nonblocking socket whose shared status flags it
  never changes, and a consumer's `set_wait` shortens that wait. Once a
  consumer has asked for the connection's one `Waker`, the wait is a
  `poll` over exactly two descriptors, the stream and the waker's own end
  of a private nonblocking datagram pair, readable only, for the same
  budget rounded up to a whole millisecond and capped at 65535 (a longer
  wait ends early and the loop waits again; a zero wait is a probe); a
  wake ends it after draining at most 64 queued wakes, so wakes sent
  together are one, a wake sent before the wait is not lost and one left
  queued is another turn, and the stream is read only when poll reports
  it, for what is left of the budget. The no_std inbox computes the poll
  timeout and remaining read wait and counts interrupted drains against
  the wake limit. The host supplies the poll, receive and elapsed time.
  A program whose work arrives on
  another thread (td-term's PTY output) wakes the loop when it sends
  instead of being served on a short wait. A waker whose connection has
  gone reports an error, without a `SIGPIPE`, rather than blocking.
- The no_std `td-widgets::client::Objects` table preserves the kind of a
  retired device until a complete `delete_id` releases the slot.
  The table checks keymap and selection send schemas before waiting
  for a right. It routes dynamic events by slot kind and validates
  completion payloads before the host acts on them.
  The table is dense. The fixed ids 1 through 9 are published in
  order before any dynamic id from 10, a slot is reused only after
  `delete_id` (for a consumer's object, only when its tag says it is
  retired), and exhaustion is a diagnostic. A consumer allocates and re-tags
  only its own objects: the client's slots and free ones refuse `set_tag`,
  so no consumer can free, fix or double-allocate an id. At most 128 live
  registry entries of at most 256 bytes each. An invalid event, an
  unexpected `delete_id`, a protocol error, or the removal of a required
  global the consumer does not forget ends the connection with a diagnostic.
  The no_std `td_widgets::client::display_message` checks the whole
  event before returning a borrowed protocol error or an id to release.
  The same module checks the exact payload size before a ping reply,
  callback retirement, format change or buffer release. A malformed
  release cannot clear the busy flag or trigger a pending scrub.
  It checks active and retired seats against the same event schema
  and validates the entire preferred scale before replacing the old one.
  Diagnostics use the client's allowance, with an empty string on refusal.
  At most 256 events are dispatched before the turn ends and draws again.
  The first buffer must be submitted within 20 seconds of the registry
  request; after it a hidden surface may wait indefinitely for its frame
  callback. The no_std `Presentation` tracks submission eligibility,
  callback retirement and whether a first frame has made live retries
  possible. `present` refuses a zero axis, an axis past the raster's 8192
  ceiling or a frame over 32 MiB before any request. The client reserves
  three buffer slots at startup in the no_std `Frames` pool. The pool
  validates window geometry, then checks readiness before touching the
  raster or backing files. It owns the repaint history and sequences
  replacement, painting and submission through host operations. The no_std `td-widgets::client::frame_slot`
  checks the raster extent and selects among these slots using only the
  sizes of released buffers. The no_std `frames::prepare_in` retires a
  replaced buffer before the host creates a file and preserves the order
  of the remaining slots. At most three SHM frame files stay live.
  The optional DMA-BUF path in `td_widgets::client::Protocol` tracks
  up to three additional host-owned images, including pending imports.
  One slot holds one params object until the compositor replies. Destroy
  params on either valid reply and keep its id retired until delete_id.
  A failed import permits SHM fallback. A created buffer shares the
  server id space with both selection protocols. Its id may replace
  a retired offer before the sync covering that offer returns.
  Check the image extent again before attaching it. Only a complete
  commit makes the image busy and only its release permits reuse.
  Both paths share the surface callback and bounded frame description.
  A completed DMA-BUF may supply changed pixel rows relative to the
  last surface commit. Use the same band validation, whole-image fallback
  and one-row damage for unchanged pixels as for SHM. The client must
  still supply a complete image in each attached slot.
  After an imported frame, the raster reports no pixels and the next
  SHM paint must replace the whole frame. The host owns GPU completion,
  storage and disposal. The SHM scrub operation covers only CPU storage.
  The no_std `td_widgets::present::Layout` supplies the pool size, stride
  and pixel format for both XRGB frames and the ARGB cursor. Only the SHM
  pool creation request borrows the file. The no_std publisher reserves
  the ids before sending and retires the pool id only after sending
  the buffer creation and pool destruction requests.
  The no_std `BufferState` records the written frame before submission,
  marks it attached only on success and excludes pending scrubs from reuse.
  A written frame borrows the pool exclusively until submission. New
  buffers are published after all their pixel writes succeed.
  `Frames::present_in` sends only backing and write failures to
  recovery. It asks the host to clear the startup deadline only
  after the surface commit succeeds.
  The no_std `td_widgets::frames` scrubs all released SHM buffers even on
  an error, retaining the first failure. It finishes pending scrubs on
  release. `frames::zero` covers the exact file extent in positional
  writes of at most 64 KiB and stops on the first failed write. A
  retry restarts at offset zero. Closing the pool retries all pending
  scrubs, including busy buffers. The host retries any failures on drop.
  The initial empty commit and frame commits share
  `Presentation::commit`. Only a successful configure acknowledgement
  makes the surface configured. A later send failure preserves that state.
  A submitted buffer is immutable until
  `wl_buffer.release`, a frame callback does not release it, a free buffer
  of the frame's pixel extent is preferred (the extent alone sizes the pool,
  so a consumer's other layout changes reuse it), a free one of another
  extent is destroyed and replaced, and while all three are busy nothing is
  painted. A frame is painted into the client's one raster and written
  into the buffer's file: whole when the file holds no frame (new, or
  zeroed by a scrub), otherwise only the pixel rows changed since the
  frame it holds, by the client's count of frames and the frame each
  row last changed in. The no_std `td_draw::Painted` supplies stale byte
  runs at the original raster stride. The no_std `FramePlan` paints and
  writes these runs through the host. A failed write invalidates both
  the repaint and the backing buffer’s frame. The no_std `Geometry` keeps window dimensions in
  surface coordinates and emits damage in buffer pixels, then requests
  the callback before committing. It damages the rows the paint answered,
  one row when it answered none, or the whole buffer. A paint that fails
  leaves the raster holding no frame, as a scrub does, so the next paint
  is told so. The pointer image is one immutable 1536-byte ARGB8888 pool
  built on the first `show_cursor` after ARGB is advertised.
  The no_std `CursorAction::apply_in` writes all cursor pixels through
  the same host output as frames before publishing the pool. Only a
  storage failure before publication can defer the cursor.
  `Protocol::show_cursor_in` uses the current pointer and enter serial
  on retry and retains the image only after a complete publication.
  The no_std `CursorImage` sets the role before attaching, retains the
  ids after a single release and refuses a second release.
  Later calls only re-send `set_cursor` with the new
  serial, relying on core wl_surface content staying attached across pointer
  leave and unmapping (enter makes the pointer-image association undefined,
  not the cursor surface's committed contents). The no_std client loop
  requests the registry and initial sync, then schedules event delivery,
  the consumer's end of turn, cursor retries, drawing and the next read.
  The host supplies the clock and transport. Each turn starts from
  the idle wait, so what the consumer's `end_turn` sets decides each turn's
  wait. The no_std `td_widgets::client::Dispatch` drains events in wire
  order, ticks before each delivery, checks for close immediately
  afterwards, enforces the turn cap
  and keeps a single event whose right has not arrived at the front of
  the queue. Dispatch checks the client schema first, consulting the
  application only if the client requires no right. When a required
  right is missing it checks the deadline and cancels repeat before
  notifying the application. After drawing, Dispatch caps the consumer's
  wait by the frame and cursor retries. The loop installs the resulting
  wait even on a closed or full turn. An open, non-full turn reads
  with that wait capped again by the parked event's original deadline,
  using elapsed time supplied by the client. The consumer's `descriptor_wait` is told
  each turn it waits.
- `td-widgets::client::Toplevel` stages the last complete toplevel
  configure. Only a complete surface configure applies its activation
  and consumes its size. A serial with no proposal keeps activation
  unchanged and supplies no size.
- The no_std `Protocol` owns the registry, objects, seat, surface,
  cursor image and frames for one connection. Descriptor preflight
  and dispatch use the same object and offer tables. Its internal
  DMA-BUF handler checks imported buffers and params first. The
  `Router` then checks the server offer namespace and
  routes fixed ids and client slots. It applies seat capabilities,
  pointer events, selection changes and retirement barriers. It takes
  keymap and source send rights from one host `EventStream`, clears
  offers on keyboard focus loss and withdraws a cancelled source before
  reporting cancellation. The host
  sends registry binds and word requests and tries to show the cursor
  before delivering a live pointer enter. Display may wait for ARGB or
  a storage retry. Retired pointers still require a
  complete event and cannot request a cursor. The router validates
  frame callbacks and cursor releases before consuming them. A backing
  buffer release completes any pending scrub through the host before
  `Protocol::handle_in` returns the event.
- The no_std `SurfaceState` tracks formats, preferred scale and toplevel
  state. A complete first ARGB format event prompts the host to show
  any waiting cursor. The host sends ping responses and applies the
  configure and close outcomes.
- The no_std `td-widgets::client::Globals` table validates a complete
  registry announcement before copying the name or adding an entry.
  It keeps up to `GLOBALS` entries in numeric order. It reserves space
  before binding. `Globals::bind_in` constructs the complete request
  for each required global, including consumer bindings, and records
  the name only after a successful send. It retains required names in
  bind order until the consumer explicitly forgets them.
  It selects compositor v6 only for requested scale events when available,
  otherwise v4. The no_std `Request::encode_in` completes required and
  optional binds, word requests, titles and application ids before the
  host sends any bytes. `Globals::complete_in` validates and retires the initial
  callback, publishes the fixed ids before allocating a seat and stops
  on the first failed request. It marks the client bound only after the
  requested selection devices available on that seat are set up.
- The seat is bound on the initial roundtrip, after the toplevel: the lowest
  global offering `wl_seat` v5 or newer, at the lesser of its version and 7,
  and marked required; without one the client is still bound and the
  consumer decides. The no_std `td_widgets::client::Seat` owns device
  lifetimes, focus and selections. The host transmits its requests.
  The keyboard and pointer are created only after their
  capability bits, the pointer first, and released when a bit clears; a seat
  name over `NAME_BYTES` and an unknown seat event end the connection. A
  released device's events are schema-checked and drained until `delete_id`,
  a keymap's right dropped unread, and its replacement is a fresh id.
  On removal of the bound seat, `Globals::removed_in` releases the keyboard,
  pointer, selection devices and seat. It forgets the global and reports
  `SeatRemoved` only after successful release. Keymaps and selection
  sends consume rights (`unsafe/td-ui.md`). The keymap reader accepts
  only format 1 and requires a regular file covering the advertised
  1..=1 MiB extent read positionally at zero, so the compositor's shared
  offset never moves, UTF-8 with one trailing NUL, compiled whole by
  `keyboard` before any press translates (the compiler's own `parse` takes
  the NUL as optional); a refused map leaves none, and every map cancels
  repeat and awaits a modifier snapshot. Keyboard enter and leave must name
  the surface and are the repeat policy's focus gain, with the held keys,
  and loss; the modifiers event is its snapshot, and the first after a map
  and focus is `Ready`, from which presses translate, and each later one
  whose roles (`Keymap::held`) differ from the last reported is `Held`,
  once per change (the `Ready` snapshot's roles are the baseline, not
  reported: a consumer starts from none, and a release from them is a
  change; leaving, and a new map, clear the roles without a report,
  `Focus(false)` and `Keymap` being the consumer's cues); the timing
  event is
  its rate and delay, at the consumer's clock. The pointer's events are
  decoded by `pointer`, which refuses unknown opcodes, truncated or trailing
  payloads, invalid axis and source numbers and invalid button states; its
  enter must name the surface, is remembered as `entered` until leave, and
  shows the pointer image at its serial, or on ARGB's arrival while inside;
  the image is built once, and later enters only re-send `set_cursor`.
- The clipboard: one seat-bound data device over core v3, bound after the
  seat at the v3 cap and not required, only when the initial registry offers
  both, its manager and device taking the two ids after the seat's; a
  manager advertised later is not bound. Offers are the server's ids at or
  above 0xff000000, at most `OFFER_LIMIT` retained, live and retired
  together, and a live id never reoffered, either an error; each offer's
  first `ANNOUNCEMENTS` MIMEs are inspected and later ones drained and
  ignored, of which the two text spellings, in any ASCII case and up to
  `MIME_BYTES`, are kept as announced, the explicit UTF-8 one preferred and
  no other encoding or parameter form considered, and likewise the two
  picture types, PNG preferred. The no_std board encodes the complete
  receive request with the selected offer id and its original MIME
  spelling. A picture request also retains that spelling before the
  host sends the destination. The selection names a live
  offer or nothing and retires every other; keyboard leave, keyboard loss
  and the device's release retire every offer and clear the selection; a
  drag's offer is retired without accepting, finishing or selecting it, a
  drag naming the selection's offer is an error, and a retired device's
  offers are retired at once. A retired offer is destroyed once and its id
  dropped behind one outstanding `wl_display.sync`, a batch of retirements
  sharing one, by id and generation, so an id reused before the callback
  survives it; retirements while one is outstanding coalesce behind the
  next. The no_std `Selections` sends destructors in offer-id order
  through the host and queues one barrier per batch, stopping on the
  first failed request. The no_std `Board::publish_in` admits all four requests before
  the first send. `offer_selection` creates a source advertising `UTF8` then `PLAIN`
  and sets the selection at the consumer's serial, destroying the previous
  source. `Selections` switches the live source after publication and
  retires the previous id after its destructor succeeds.
  `withdraw_selection` destroys the live source, if any, and sends
  nothing else; a send on the live source for either MIME, in any ASCII
  case, pops its right and hands it on as `Send`, any other send (a
  retired source's, another MIME's) pops and drops exactly its right, and
  the compositor's cancel destroys the live source and is `Cancelled`.
  Removal of the manager's global releases the source and device and
  is `Released`; seat removal retires the offers with the keyboard,
  then releases the pointer, the source and the device, then the seat;
  the manager has no destructor and stays inert, and a retired device's
  events are schema-checked and drained until `delete_id`. Every event
  schema is checked whole before a right is waited for or consumed.
- The primary selection: only for a consumer that called `want_primary`
  before the initial roundtrip, one seat-bound
  `zwp_primary_selection_device_manager_v1` device at v1, bound after the
  clipboard's under the same rules and taking the next two ids, its
  outcomes `Primary` rather than `Clipboard`. It is the clipboard's
  machinery over a second board: the same offer budgets, selection,
  retirement barriers (one outstanding per board), source with both text
  MIMEs, send, cancel and release, and the same focus rule, keyboard leave
  and loss retiring both boards' offers. Its protocol has no drag, no
  actions and its own opcodes, which `Board` holds: `set_selection` 0,
  device destroy 1, offer `receive` 0 and destroy 1, and the source's
  `send` event 0. Its manager is left inert like the clipboard's, though
  it has a destructor. The boards share the server's id space, so an offer
  id one board holds live is an error on the other, and one it holds
  retired, its barrier still out, is dropped there and owned by the newer
  board. The no_std `td_widgets::selection::Selections` binds each
  optional manager and device in order, owns both boards, and checks
  device and offer events against their shared namespace.
- The repeat policy (`repeat`) keeps up to 768 distinct keys in reusable
  storage. The focus snapshot is capped at 768 entries before deduplication.
  The no_std `td-widgets::client` decoder borrows native-endian words
  from a complete keyboard event. Its `KeyboardState` owns focus, repeat
  and modifier transitions. A complete keymap event consumes one right
  even on a retired keyboard. Only the live keyboard calls the host
  reader. On focus loss the router calls `Selections::clear_in` to
  clear the clipboard then the primary selection. Device release in
  `Selections` clears offers and withdraws the live source before the
  device destructor. The binding stays available for late offers.
  `Input::focus_words_in` decodes the words
  directly into the held-key buffer after admitting its growth.
  `keymap_in` validates the wire format and advertised size before
  requesting file metadata. It admits the read buffer, requests one
  exact read at offset zero and checks termination and UTF-8 before
  handing the whole map to the compiler. The caller supplies the file
  operations and the allowance for the input buffer and diagnostics.
  The compiler retains its own allocation policy.
  Presses share the dispatch allowance for held keys, the translated
  chord and refusal diagnostics. Storage refusal returns an empty error
  string and preserves the prior held keys and repeat. For empty press
  or keymap errors the widget window uses a
  static `keyboard: storage refused` notice so the pinentry filter still
  recognizes it.
  Focus gain installs its held keys without typing or arming repeat, and
  presses wait for the modifier snapshot that follows; duplicate presses
  and unmatched releases are ignored; focus loss clears the held keys,
  the modifiers and the repeat; a modifier change and any new press
  cancel the old repeat, a release only its matching one; a map change
  cancels repeat and requires a new snapshot; a negative rate or delay is
  malformed and a zero rate disables repeat; rates above 1000 Hz clamp,
  intervals round upward to whole milliseconds, and a new positive rate
  and delay retime the current repeat from the clock they arrive with; at
  most one repetition fires per `repeat` call, missed repetitions are
  dropped, never burst after a stall, and timer arithmetic is checked,
  with exhaustion disarming the repeat.
- The raster writes only inside the validated surface and each draw's
  clip; row padding and bytes beyond the frame are untouched, and every
  refusal precedes every write. Medium-weight fringe colours derive from
  the explicit background a caller paints, never from buffer bytes.
- The pixel backend is a seam. Every widget and scene emits a semantic
  draw stream, `Fill` rectangles and `Glyph` scalars in a `GlyphStyle`,
  into a sink; none reads or writes buffer pixels. A `Glyph` names a
  Unicode scalar and a style, never a bitmap, so the glyph source is the
  font mount's alone. `Raster` executes that stream into a software XRGB
  buffer today; because the stream, not the buffer, is the toolkit's
  contract, a backend that keeps the cell model is a swap below this seam,
  executing the same draws at the same scalar positions: a GPU or
  glyph-atlas executor, or antialiasing that shades a glyph's coverage
  within its cell. Only proportional or variable-advance layout, which
  moves the scalar positions the widgets emit, is a remodel above the
  seam. td-editor/DESIGN.md owns the reference backend's operation set and
  lists the version-1 exclusions, antialiasing among them. Draw-stream
  oracles are the portable contract every backend keeps; the exact-pixel
  oracles and the `--preview` checksum pin the current software backend.
  `Raster::with_face` executes `Glyph` through an outline face's atlas,
  opt-in per raster, and changes no draw. It paints each glyph in the
  face's cell, so it keeps the cell model only for a composition laid
  out on that cell; the widgets lay out on the bitmap grid, so a
  consumer opts in with a face fitted to that grid (`Face::fit`) until
  runtime cells (increment 25). Prose is that remodel for the glyphs
  that name a prose family alone: a prose consumer emits the positions
  `prose::wrap` measured, and `Raster::with_prose` draws them from the
  faces measured; every `Cell` glyph's draw is unchanged.
- The atlas is one 1024 by 1024 page (1 MiB) of at most 8192 keys (fewer
  when made `with_keys`), placed
  and missing together, with a pixel of gutter right of and below each
  entry, zeroed when it is placed and inside the dirty band; a full page
  or spent budget resets it whole under a new epoch, a held key keeps its
  slot, and a mask that with its gutter would not fit the page, or whose
  alpha is not its width by height, is recorded missing. An entry is valid
  in the epoch that placed it. A face is 6 through 256 pixels per em with
  a cell of at most 512 on an axis, each style covered at its own units
  per em. A prose size is 6 through 192 device pixels per em
  (`prose::MIN_SIZE`, `MAX_SIZE`), refused or clamped by name, and the
  prose faces' pages of sizes other than their scale's prose size are at
  most `prose::PAGES`, one family at one size each, held with their
  shared scratch in at most `prose::ATLAS` bytes: a new size takes the
  place of the page drawn from longest ago and covers into its storage,
  and a page let go is made again when its size is drawn. An outline
  whose mask at a face's size would pass the axis is covered at the
  largest scale that fits, so a glyph is never refused for its size. The
  executor writes only inside the glyph's cell and the draw's clip (a
  prose glyph, which has no cell, only inside the draw's clip),
  only pixels with coverage, each the style's background moved
  toward its ink by the coverage, and never reads the buffer; a scalar the
  face lacks or refuses draws the bitmap face's glyph centred in the cell,
  and other primitives are the bitmap raster's unchanged.
- The outline reader and its coverage are bounded before they allocate
  or recurse: a 32 MiB font, 64 tables each inside the file, a glyph's
  range inside `glyf`, 8192 points and 1024 contours per outline with
  composites included, a composite depth of 8 and 256 components per
  glyph at every depth together, and a mask of at most 512 pixels on an
  axis, which a face keeps by covering a larger outline smaller. A
  refused glyph leaves an empty outline, a refused mask the
  caller's mask as it was. Hinting bytecode is skipped, never run.
- Every budget carries over from td-editor unchanged: 1 MiB keymaps, the
  parser's token, depth, keycode, type, virtual-modifier, level,
  interpretation and modifier-map ceilings, and a 768-key held set.
- Production code has no `unwrap`, `expect`, panics or panicking indexing;
  invalid input returns a diagnostic or error naming the item.
- `unsafe` is confined to `sys`, the transport's raw module, under
  `unsafe/td-ui.md`: two function-scoped allowances, one syscall
  instruction carrying `recvmsg`, `sendmsg`, `fcntl` pinned to
  `F_DUPFD_CLOEXEC`, `F_GETFL` and `F_SETFL`, and `poll` over the
  connection's stream and its waker, one descriptor adoption site, and a
  crate root that denies it. Only `wayland` and `clipboard` name the
  module, the transport through its four wrappers and the clipboard's
  destination owner through the two status ones, each at one site.
  Reusing it does not transfer authorization to a new consumer, which
  gets its own roster entry. The toolkit has no PTY: td-term takes it
  from td-pty (`unsafe/td-pty.md`) and forbids `unsafe`.
- The terminal modules keep the bounds `td-term/DESIGN.md` §2 states
  for them (CSI parameters, grid, history and reply ceilings) and admit
  a reply whole or not at all; the keyboard-queue and PTY-output
  ceilings and the rule never to join a PTY reader or writer on a
  teardown path (§4 there) are td-pty's. That
  document is the terminal's behavioural specification; this one does not
  restate it.
- The toolkit mounts the process status reader by exact repository path.
  `td-widgets` mounts the compositor's wire codec, font, font data, filter and
  report-text predicate
  for the toolkit and its consumers. A future
  move of their canonical home updates staging, check mappings and every
  consumer atomically, as td-editor/DESIGN.md already requires.
- The text entry's masked mode is a plain rendering option, not a trust
  boundary. It draws a fixed mask glyph for each of the field's
  characters instead of the characters, so a consumer can collect a PIN
  or passphrase; the widget asserts nothing about whether the field is
  trusted, and td-ui does not gate its use. Anti-spoofing is the
  consumer's: a field collecting a secret must be presented only within
  the compositor's secure-attention and trusted-input path, which
  `td-install/ENCRYPTION.md` and Principle 7 require. td-ui provides the
  primitive; the consumer verifies it is used appropriately. A masked
  `EntryModel` adds only that it never hands its text to the clipboard
  and that its word motions do not show where words break; that is no
  trust boundary either.

## Test contract

`tests/keyboard.rs` and `tests/xkb.rs` are td-editor's suites moved intact,
with the `tests/fixtures` directory: the libxkbcommon-generated `us.xkb`
map, the independent type and key oracles, and the retained
`XKB-COPYING`. `tests/fixtures/README.md` records their provenance and
reproduction. td-editor's in-file window tests read the same fixture by
relative path rather than carrying a copy.

`tests/raster.rs` holds the pixel oracles moved from td-editor's render
suite (fills and glyphs at every scale and weight against per-pixel
references), the bitmap face's bold smear and italic lean with Medium's
fringe following them, per pixel at two scales and clipped to the cell,
the validation order, a literal surface's ceilings, a
composition for another surface refused unpainted, and scrollbar
proportions along both axes. td-editor's render suite keeps the
scene-level oracles and the `--preview` checksum, which is byte-identical
across the move.

`tests/sfnt.rs` encodes its own fonts, with every compact coordinate form,
flag runs, both loca formats, both character-map formats and composites,
and holds the reader to them: metrics, format 4 through deltas and the
glyph array, format 12 across planes and preferred over format 4,
advances past the long metrics, every coordinate decoded exactly, empty
glyphs, composite offsets, the three scale forms, scaled offsets, nesting
and point matching, and every directory, fixed-field, loca and glyph
refusal by the item it names, a glyph header under ten bytes among them;
the point budget admitted exactly, the component budget admitted at 256
and refused at 257 in one glyph and crossed by a fan-out, both offset
flags together taking the unscaled one, a broken format 12 passed over
for the format 4 beside it and refused when alone, and both overlap flags
read and cleared with the outline.
`tests/coverage.rs` holds the rasterizer's oracles over hand-built
outlines: an aligned square exactly covered and placed, half-pixel edges
at half coverage, direction independence, a hole and a clamped overlap, a
triangle pixel by pixel against a 64x64 point-sampled reference with its
area, a curve and an all-off-curve contour against their closed-form
areas, start-point independence, empty and degenerate outlines, every
refusal leaving the mask untouched, reuse across sizes, flagged overlaps
resolving to their union on the finer grid (and past its axis covered
unrefined), and a mask reading zero outside itself. For fills, every
report checked inside the region, in order and over no cell twice: a
rectangle at fractional offsets covering each pixel by its overlap,
circles against their exact area within a 48th of the perimeter, a ring
a hole by even-odd and by opposite windings and a disc by nonzero, a
path box-filtered from twice the scale equal to itself across band
seams, a shape past the right edge reported as a span and a solid run,
a triangle with vertices at ±2²⁹ and an f64 offset of 0.3 against its
integrated coverage, a circle of radius 5·10⁸ crossing the region at a
bounded cost, a 4096-row fill holding one band of scratch, the work of
one rectangle, of a straight cubic and of a slanted line pinned
exactly, the rectangle refused one unit short (the rasterizer then
filling as before), and the region axis and map refusals; against each
cell's exact area, slanted edges across the left edge and edges right to
left across both, each shape wound both ways, a rotated and skewed map,
open subpaths closed at each move and at the end, a quadratic as the
cubic it is, and a curve reaching less than a cell into each side of the
region; solid runs of fractional rows under both rules; a fill within
a clip rectangle exactly its area within it (on its edges, within a
pixel of each, past every side, and a slanted arrow not convex), a
cubic wholly right of it winding as its chord, a run ending at its
side a third covered, one of no area filling nothing and one not
finite refused; points not
finite, mapped past f64's range or past 2¹⁰⁰ refused, along a row too,
and a shape with vertices at 2¹⁰⁰ filled; a fill of exactly
`MAX_FILL_EDGES` edges filled and one more refused, and a refused fill
past the bound letting its room go; a caller's lower limit kept exactly
by a fill, a stroke and held dots, and a limit above the bound taken as
it; the scratch within `scratch_bound` after a fill and a stroke at a
limit, at three widths, and every part at its most to the byte, the bound that and
the most a part holds while it moves; room for exactly 16384 edges kept
after a fill and more let go, also after one that finished across bands,
and for exactly 4096 held dots after a stroke and more let go;
scratch refused by the caller's reservation allowance at each growth for
a glyph, fill or square-capped stroke, with an unchanged glyph mask on
refusal and identical coverage on retry;
and a fill, finished or refused, leaving the scratch clean for the glyph
or fill after it. `tests/coverage_pins.rs` pins glyph coverage byte for
byte (see "Reader and coverage"). `tests/stroke.rs` holds strokes to the
fill of the polygon each should be, or to its closed-form area: a butt
line, slanted and a quarter pixel wide; round and square caps; dots of
zero-length subpaths under each cap, a lone move undrawn and a square
dot along the direction before it; a miter past its limit equal to the
bevel and within it adding its tip; a closed rectangle under each join;
dashes at an offset, a negative offset, an odd count, all zero and
restarting per subpath; a closed subpath's last dash joined to its
first; a non-uniform and a skewed map, and round caps under a map
eight times larger, within the device tolerance; a cusp swept round; a
dash pattern too fine refused for its work, one a billion units long
off the region costing what its offset does, and one through the region
cut near it alone; a pen of 10⁹ round-capped and joined for under 500
units; the work of a butt line pinned exactly; strokes refused
at their last row and finished leaving fills after them clean;
coincident points changing nothing; a mirror and a crossing; the edge
bound; a butt line exact within a clip rectangle on its edge and a ring
within one as near the annulus as the whole ring is; and every
refusal. It pins too a fine pattern's quarter-pixel
period along the map's greatest stretch and its duty in spans and runs,
a round cap whose arc alone reaches the region, the stroke's band of
fine cells, the work of a dashed line off the region, of held dots and
of a curve's steps, a wide and a hairline round cap's halvings, the held
dots' bound, a line traced out and back off the fine rows, a smooth line
and curve junction, a curve's ends read once, a disc whole at its centre
and a last dash joined across a curve's start; the tolerance a join is
let go within, a hundredth either side of it under maps a quarter to
four times, rotated and stretched one way, and a line turned back
within it from a curve's end; and closings within it, solid and dashed,
ending along the first step, whole and in tiles.
`tests/stroke_oracle.rs` mounts the review's independent oracle
(`tests/stroke_oracle/`, a stroke as the union of convex pieces sampled
under the map's inverse, and a second sweeping the pen along the true
cubic) and its seeded batteries: no cell wholly inside a random
polyline's, dashed polyline's, curve's, arc's or closed polygon's stroke
under 253; polylines and dashes within the oracle's measured bounds, no
cell read past the stroke by its guard; strokes whole and in tiles
within two levels; closed lines and curves turning into their start at
0.9 to 2 times the tolerance, solid and dashed, under mirrors, swaps,
rotations and skews, none read 2 pixels past the oracle's stroke, the
solid ones without holes, and all the same in tiles; a circle's cubic
junctions over-reading at most an eighth; lines run on exactly into curves under a
rotation within 12 levels of the oracle; the named regressions of closed
and wide strokes; and the costliest strokes' charges a cycle. Its long
batteries, timing and memory probes are `#[ignore]`. td-font's `tests/fonts` is
the encoder those fonts come from, shared with `tests/face.rs`.
`tests/atlas.rs` holds the page over hand-built masks: placement apart
with its gutter, the coverage copied intact, shelf sharing, the dirty
band, blank and missing slots taking no space, the reset of a full page
keeping only the mask that did not fit, the key budget and an atlas
made for fewer keys resetting at them, each entry's
gutter zeroed after a reset over opaque bytes, a held key keeping its
slot and a short alpha recorded missing.
`tests/face.rs` holds the face and the executor: the cell from encoded
metrics at two sizes, the size, advance and byte refusals, a glyph covered
once with misses remembered, and pixel oracles over a buffer of garbage
(so nothing is read back): ink and the half-covered blend from the
explicit background, the cell and draw clips, blank glyphs writing
nothing, the missing glyph equal to a bitmap raster's centred one at
scales one and two, every weight drawing the regular style even when the
face has a bold one, a glyph's font style drawing the style the face has
(bold, italic upright without an italic, bold italic as bold, and a
scalar the face lacks bold through the bitmap fallback), the bold style
at the bold file's own units per em and falling back to its regular
outline, a Bold lookup on a face without one the regular slot, fills
and marks unchanged, and a padded stride at scale three whose padding is
never written, with origins at the i64 extremes writing nothing; faces
covering in one shared `Scratch` equal to each covering in its own, a
face made in another's atlas storage drawing as one made fresh, and an
outline past the mask axis covered smaller inside its box. For the fit
it holds the cell, size, baseline
and pen for the four grid cells and two others, the fit's refusals, an
exact square from the pen and baseline, a full-width glyph leaving no seam
between two cells, an integral advance centred to the pixel, a tall line
box leaning up centred with its baseline below the cell, and a scalar the
face lacks equal to the bitmap raster's own draw at scales one to four.
For the slanted styles it holds the style each of bold and italic
resolves to with and without each style, the italic style at its own
units per em, bold italic on a face without it the italic slot, a scalar
italic lacks covered from the regular outline, a fitted face covering
its italic at the fitted size, a refused italic, and replacing the
slanted styles emptying the atlas so an old slot does not answer.
`tests/typeface.rs` holds the face fitted at each scale, kept while the
scale holds and replaced when it changes, the typeface's refusals, a
raster given a typeface drawing exactly as one given the face fitted at
its scale, at two scales in turn, the `notices` literal naming the
directory the loader reads, and the loader over a directory the test
writes: the regular style read, and a missing file, a file past the
reader's bound (refused before it is read), a refused font and a
directory each an error naming the path; and a widget program's four
styles loaded as a typeface whose faces keep bold, italic and bold
italic at scales one, two and one again, an upright typeface resolving
every style to regular, a refused slant, the bitmap setting, and a
missing style refusing the typeface.

`tests/prose.rs` holds prose. On the bitmap face: `Metrics` answering
the cell for every family at scales one to four; `wrap` breaking after
a space, a full line held, hanging trailing spaces dropped, an overlong
word broken, spaces before a moved word dropped rather than left as an
empty line (leading ones and after a newline included) and spaces that
fit kept, newlines (an empty line and a trailing one), leading spaces
kept, a line holding a glyph at width zero, a tab a space and a control
the replacement; a wrapped line's draw stream exactly `text_run`'s of
its text at scales one to four; `draw` nothing off the damage and
nothing from `OVERHANG` past the clip; pieces keeping each run's bytes,
extents and tag, and `hit` finding them and nothing past the ends; a
prose glyph without faces equal pixel for pixel to a `Cell` one; and a
page of prose read back by `driven::text` as its text. Over fonts
`fonts` encodes: each scalar's advance and source from the family, the
monospace face and the bitmap face, `Mono`'s and `Cell`'s, the line from
one family's ascender to the other's descender, and both at scale two;
a hundred pens summed in subpixels without drift; wrapping by pixel
width at four widths, an overlong word, and two families' pieces and
hits on one line; a repaint whose damage ends at the pen of a glyph
hanging left of it equal to the whole paint inside the damage and
untouched outside it; a prose glyph's ink at its pen and the line's
baseline with its fractional edge blended, clipped to its draw's clip
and not to a cell, taller and wider than one; a scalar the family lacks
equal to the monospace face's glyph, one neither has equal to the
bitmap glyph on the line's baseline at two scales, and the rule without
the monospace face the bitmap one's; a `Cell` glyph unchanged by the
faces; a raster lending the metrics of its faces across scale changes,
and the cell's without; `Faces::new`'s refusal by family and style; and
the loader over a directory the test writes, sharing a typeface, silent
under `bitmap`, and naming a refused file, a missing style's path and a
missing family's places. At a size, over those fonts: the bound refused
and clamped by name, the default and `overhang` an em at each size;
each family's, the monospace face's and the bitmap face's advances and
the line scaled with sizes from the least to the greatest at three
scales, the prose size named measuring as the default and the cell's
answers without faces; a glyph's ink exactly its advance wide and its
hang inside an em at five sizes; the prose size named drawing pixel for
pixel as the default at scales one to four and taking no page; a scalar
no face has drawn as the bitmap face at its whole scale for the size;
`wrap` measuring each run at its size and `draw` reaching the em of a
line's largest size; the pages held to `PAGES` over 21 sizes in three
families, none for the scale's own size and none kept across a scale
change, and `ATLAS` the sum of its pages, key maps, shelves and
scratch; a page let go and made again drawing as one made fresh; the
page drawn again kept and the eldest let go instead (a ninth size after
redrawing the first lets the second go); every page, made and remade,
resetting at `PAGE_KEYS`; a style at its own units per em scaled by
them at every size; a frame of twelve family and
size pairs drawn three times in a cycle past the cap equal to each draw
made with faces of its own; a family or monospace face refused that
does not size at `MIN_SIZE` or at `MAX_SIZE`; a glyph past the mask
axis at `MAX_SIZE` measured and drawn from its family inside its
advance on one page, however often drawn; `reach_at` bounding a deep
glyph's and the bitmap face's ink past the line box; `top_at` putting
glyphs of three sizes on one baseline; and measuring faces and drawing
faces made apart laying, measuring and drawing the same lines at five
sizes and two scales. Five more read the pinned faces where the
image and `./install-fonts` put them (`/etc/fonts/noto` and the XDG data
home's `fonts/noto`, and the monospace face's two, never a host font
root, so they never describe a host's packaged Noto), and are ignored
unless asked for, since the gate has no faces; asked for without the
faces they fail. With `./install-fonts` run, or with `XDG_DATA_HOME`
naming the data home of an install,
`cargo test --manifest-path td-ui/Cargo.toml --test prose -- --ignored`
holds Sans and Serif's real advances ('i' under half of 'm' in every
style), the line Noto's metrics give at four scales (22 and 17 at one),
a paragraph wrapped greedily under three widths with no word broken, a
long line's pens without drift, a private-use and a box-drawing scalar
from the monospace face with its advance and from the bitmap face
without it, a scalar no face has from Unifont, and Noto Sans's 'W'
drawn past a cell and clipped to its draw.

`tests/chrome.rs` holds the band oracles, draw-stream checks that read each
band's fills and glyphs: the menu bar's fill, its labels from cell
one and a header's cell extent; the panel's selection highlight, disabled
dim, check prefix and right-edge shortcut, and `step`'s wrap over the enabled
rows; the tab strip painting the active tab paper under a top and right
border with a dirty star, and an empty strip still filling its row with no
tab; the text block wrapping at its columns across a newline; and the status
row truncating a long line to an ellipsis in the last cell; and one
whole-surface pixel oracle rasterizing the status band to confirm its
border and fill land and the rows above stay untouched. The list adds
its own: the selection highlight, disabled dim, star mark and
right-aligned column, the four bezel bands round a chrome face behind
the rows with the selection clipped inside them, a remainder row above
the lower bezel, a selection off the window drawing no highlight,
`reveal`'s least-move window and `reveal_within`'s margin kept on each
side, stopped at the ends and clamped to the whole number below half
the rows, the scrollbar thumb tracking it and a disabled bar's border
thumb, `hit` mapping a point to a row, `new` refusing a rect the
surface or the gutter cannot hold, all at more than one scale, and a
whole-surface pixel oracle for its selection, its scrollbar and the
pixels around it left untouched. The text entry adds its own: the four
bezel bands round the paper face, the one-pixel caret after the text,
the mask glyph shown in place of each character, a selection filled and
its ink flipped focused and unfocused, a dim placeholder only when
empty, a scrolled window from a non-zero first with the caret and
selection shifted, `reveal`'s
least-move window keeping the caret at the inset without a needless
scroll, `hit`'s point-to-column clamped to the shown columns, `new`'s
refusals, a stale first that cannot panic, the geometry, caret and `hit`
at a second scale and an offset, and pixel oracles that show the
selection ground focused and unfocused with the ink over it, a clean
caret column, the mask glyph rasterized to exactly the bullet, and the
pixels around the field left untouched. A field over a list whose items
fill every row is painted at scales 1-4: each closed by its bezel on all
four sides with the face a scaled pixel in, every bezel fill inside its
rectangle and off the face and every other draw inside the face, and a
repaint of a face alone streaming no `BORDER`. td-editor keeps its
scene-level render, ui and menu oracles.

For styled sections `tests/messages.rs` holds: blocks wrapped behind
their prefixes at scales one through four, a press on a prefix the
row's start and a drag over a later row copying its word; a prefix
wider than half the row cut to half at two scales, its text drawn and
pressed past the cut; a select-all copying the whole source, markup at
both ends included, a message and its section text their source, a
partial selection the source between its ends' places, one from the
shown start none of the markup before it, and a stand-in at a block's
end copying what it stands for, alone or reached into; a still click
on a link answering `Link` with a target and leaving no selection
after a jitter across a cell's middle, an unknown link none, and a
press off it, a second click, a drag across it or away and back no
link; a link's tip its target under its cells, the same link hovered
again unchanged and plain text none; an append refused as `Styled`,
`set_rich` relaying a section out wider, keeping a selection over
unchanged text and clearing one past a change or inside a changed
character, refused for an unknown message or section, a plain section
taking styled text and an excerpt keeping its cut and more row; pieces
refused for a line ending, a reversed range or one outside the source
or off a boundary, an unknown link, prefixes of unequal width or with a
control character, each leaving the text equal to before, text before
any block in a block of its own, a source past the bound, links up to
`MAX_RECORDS` and no record past it, and records counted in the list's
storage; and the draw stream at two scales: the prefix in quiet ink,
bold and italic font styles, a link's ink and underline, a strike's
line, and the code ground under a code span and across a code block's
row. In prose faces, synthetic ones of exact widths, at scales one
through four: text that wraps on the cell fitting a row and text that
fits the cell wrapping, rows a prose line tall, glyphs in `Sans` at
their summed pens, a drag selecting by them and `set_prose(None)`
restoring the cell layout; no row past its limit when a word carried
down leaves the next scalar no room; a mark of no width selected with
the scalar before it and a control drawn as the replacement; a link's
press and tip over its measured glyphs and a code span in `Mono`;
a prefix in `Mono` on the row's line, clipped off the text, and an
underline on the prose baseline; a bubble as wide as its text measures;
`Look::MONO` in `Mono` with no ground, plain on the cell; a new
scale measured again; `Look::LARGER` text wrapped by its sized advances
on rows its line's height in glyphs of its size, two sizes on one row
on the larger's baseline, and both size looks plain on the cell.

For pictures `tests/picture.rs` holds a picture's bounds and its
pixels' length, the fit size keeping the aspect, bound by either axis,
never enlarged and at least a pixel, the area average over
premultiplied samples in the raster's order (a transparent pixel adding
no colour, a fractional shrink weighting each pixel by its overlap along
either axis, a flat picture shrunk keeping its colour), and the raster's
blend of a fitted picture over its buffer inside the clip and no
further than the picture; and `tests/messages.rs` holds a picture laid
as cell-high rows fitted to the columns, shrunk to them when wider and
to `MAX_PICTURE_ROWS` when taller, at its own size at scale two; each
row's draw one placement at the text area's left clipped to its row,
the list handing the picture fitted to it and nothing for an unknown
id; painted pixels on the picture and none past it, and fitted again,
smaller, after a narrowing resize; a bubble as wide as its picture; a
copy taking the picture's text, a select-all and a drag into the
lower half including it and into the upper half not, a one-row
picture's halves told apart by the pointer's height, a drag released
below the view whose last row is a picture's taking its text whole and
one released above a view starting in a picture's lower half taking it
whole too, `append` and `set_rich` refused as `Picture`; a selected
picture framed in the selection's ground and an unselected one not; a
list's tag in its ids' top bits and an id of another tag answered with
nothing; a picture scrolled partly out painting its slice from the
view's top, a half-alpha picture blended over its ground and nothing
above the list; and the picture budget refusing past
`MAX_PICTURE_BYTES` with text still admitted, freed by `remove_first`
and counted out by a `replace`.

`tests/messages.rs` holds the message list through a clipboard that
records each copy or refuses as told: bodies wrapped at a word, or
within one too long for a row, across a newline, the row heights stacked
at scales one through four; rows tiling the text, a space past the last
column kept unshown with no empty row after it at the text's end or
before a newline, and empty text and a trailing newline each an empty
row; a tab drawn as a space and an escape as the replacement character;
a reply, an excerpt and the first of two sections streamed in
three-scalar pieces laid out, at every step and at both ends of the
view, as the whole text is; a titled section and a message collapsed
and opened by
the title row, the header's mark and `Toggle`, hidden text left out of a
select-all, an untitled section refused; scrolling by row, page, wheel,
`Home` and `End` at every scale, a message arriving while scrolled back
leaving the view and one arriving, or text streaming in, at the end
followed; a resize at another scale and width, a rectangle too small
for any row and back, and a trim of older messages keeping the first
shown row; a view one header tall showing the header and not its gap; a
fold pressed at the end keeping its title where it was; the scrollbar's
thumb at the foot at the end, at the top at the start and the whole
track disabled when everything fits, and dragged, jumped to, released
and cancelled; `NextMessage` and
`PreviousMessage` focusing and revealing a header, as `focus_on` does
for its owner (one past the list refused), and `Toggle` folding
the focused message and revealing its header; a drag past the view
scrolling a row a motion and asking a repaint when only the view moved;
a drag across a header into the next message copying its text with a
blank line between and no chrome, and past the view's foot running to
the end; every press and drag between two places of a section with
empty, leading and trailing lines and a wrapped row copying exactly the
source between them, a select-all the whole text, and across messages a
blank line between and nothing of a section only touched at its end; an
empty section held whole keeping its place, as the whole-message copy
does; Shift moving the head from the kept anchor; a double click
selecting a word, its drag keeping it, the third press a first, a slow
or distant second press a single click, a word wrapped across rows
selected whole, one past a row's text nothing, and one running into an
excerpt's hidden rows ending at its shown text's end; an excerpt cut at
`EXCERPT_ROWS` with its more row, a
select-all copy holding exactly the shown text and none of the labels,
titles, status, verdict, button caption or more row, a press on a
header starting no drag, and a drag over the more row ending at the
excerpt's shown text; the header's button copying a message's sections
whole at the press, its release nothing, `CopyMessage` copying a tool
block's whole source rather than its excerpt, and a collapsed message
copying whole; nothing to copy, a clipboard refusal handed back, a
selection and a message past the clipboard's ceiling refused as too
long, and a repeat never copying; an append keeping the selection and a
replace clearing it, and a trim moving the selection and focus with
their messages or dropping them with theirs; the label, text, section,
source and whole-list bounds and their release on a trim; the row
budget refusing a push and an append with the list left as it was; a
trim never refused, laying out what fits of a list too long for its
width; a rectangle too small laying nothing out until
a resize gives it room and one outside the surface refused; a draw
stream inside the rectangle naming the label, status, verdict mark, body
and button caption with a body glyph at its cell, damage off the list
drawing nothing; and pixel oracles at scales one through four for the
header rule and ground, the focused message's highlight, the button's
bezel, the selection's ground focused and unfocused, everything outside
the list untouched, and a partial repaint equal to the whole inside its
damage and untouched outside it. `tests/confinement.rs` holds the module
among the pure set.

`src/sys.rs` and `src/wayland.rs` carry the kernel tests moved from
td-editor's adapter: close-on-exec duplication of an inherited stream,
owned and closed received rights, the ancillary walk past unknown records
and invalid entries, kernel truncation, byte-only EOF, the eight-right
FIFO budget with disconnect closing every owner, the idle wait on an
inherited nonblocking socket without touching its shared flags, poll
readiness naming each stream with a timeout naming neither and a hangup
counted as readiness, a wake ending a long wait from another thread and
before it with queued wakes drained as one, compositor bytes still read
beside a waker, a waker outliving its connection refused, write
backpressure under the startup deadline, environment precedence, and the
peer reader draining requests with their rights from a pool file that is
private, unlinked and exactly sized.

`tests/client.rs` drives the client with the smallest consumer, a probe that
fills one colour behind a marker pixel: the fixed ids and budgets by value;
the fixed ids in order and a pool crossing the socket private, unlinked and
pixel-exact; the frame callback not releasing a buffer and three busy
buffers bounding a resize storm; a release before done still waiting and a
matching buffer reused; invalid events, a protocol error, ids waiting for
`delete_id` and an oversize surface refused before any request; missing,
low-version, removed and excessive globals named; registry lookups binding
the lowest global and removal reporting whether it was required; a
consumer's objects handed back untouched and retired through their tag;
pings serviced while a frame waits and close stopping presentation; a later
free matching buffer preferred; presentation waiting for configure, XRGB and
the callback; a hidden surface without a callback deadline; the pointer
image's one pool, serial reuse and late arrival on ARGB, with decoded
motion, buttons, axes and frames handed on and another surface refused; the
seat bound from the lowest v5 global capped at v7 after the toplevel, its
devices created in order once and a name over budget refused; a keymap
crossing the socket and presses translating only after focus and the
snapshot, with arming, repeat, the timing retime and leave clearing
everything; a refused map disabling input, an unsupported format dropping
its right unread and every keyboard schema refusal; capability loss
releasing a device, retired devices drained until `delete_id` and a lost
keyboard's in-flight keymap dropped; seat removal releasing both devices and
the seat and forgetting the global; the data device bound after the seat at
v3 or not at all; offers budgeted, selected and retired behind one barrier
by generation; focus loss, drags and a retired device retiring offers and
the selection; a source offering both text MIMEs, its sends handed on or
dropped with their rights, a malformed send leaving the FIFO alone, and its
retirement on cancel, replacement or withdrawal, the last once and without a
serial; manager and seat removal releasing the source and device in order;
the primary selection bound only when asked for, after the clipboard, and
its offers, selection, receive, source, send, cancel and release on its own
opcodes, focus loss retiring it and its removal leaving the clipboard alone,
an offer id reused across the boards owned by the newer, and seat removal
releasing it after the clipboard; the complete loop on a thread accepting
split events and closing cleanly; and the loop parking an event until
its right arrives, in wire order, with the idle wait restored. Sixteen
of these moved from td-editor's window tests (the presentation nine,
the pointer image, the seat binding, the keymap reader's shared-offset
and bad-source oracle, the last a unit test beside `read_keymap`, and the
clipboard lifecycle four: offer retirement and reuse, coalesced barriers,
drag offers with the malformed-send FIFO oracle, and offer budgets with a
retired device); the editor keeps its transfer, request and control coverage
and its reactions to the client's device and clipboard outcomes.

The terminal's suites are its specification files and in-file tests,
listed by obligation in `td-term/DESIGN.md` §6. In `td-widgets`, the model's
private `vt_spec.rs` test module runs the native corpus under `spec/vt`
against its generated `expectations.txt` overlay, checks the libvterm
migration against its report and source manifest, and holds the model to
chunking invariance, malformed-stream recovery, bounded replies and
history, and the terminfo entry's attribution; its `key` cases run through
td's own keymap, compiled from the compositor's source, and `vt_keys`.
`vt_render_spec.rs`, compiled only as `vt_render.rs`'s test module, holds
the renderer to the exact PPM goldens under `spec/vt_render` and the
structural rendition, palette, cursor, selection, bell and viewport
oracles, writing an actual frame and a diff beneath the build's temporary
output on a mismatch, and holds `render_with` to its outline oracles over
fonts the tests encode (td-font's `tests/fonts`, mounted by path). `td-widgets/src/vt_keys.rs` pins
the chord table and the viewport; and `vt_terminfo.rs` its capability
order, binary layout, decoder refusals, key bytes and per-capability
effects. td-pty's own tests cover the input queue and a real PTY.
`td-ui-import-libvterm` is a developer tool, run only by hand against a
supplied archive tree.

The confinement tests in td-ui and td-widgets pin their source inventories
(including each pure
module under `td-widgets/src/prose/`, the only nested source directory), the shared
crate-root source mount and the five compositor mounts in `td-widgets`, the
worker's test-only `td-fs` temporary
directory guard, the absence of ambient I/O in pure modules, that `notices` is
three embedded texts and the outline face's literal and nothing else, the
absence of `include!`, `cfg_attr` and any dependency declaration, that the
shared sources bind no input interface, that `face_file` opens one file
after checking it and bounding the read, lists directories in one place,
builds its paths from its own names alone, reads exactly its three
directory values from the environment and writes nothing, and that
`pinned_face` reads only through it; that `theme`, `keys` and
`prose` are pure and `theme_file` reads exactly its two configuration
values, opens its file
nonblocking under its bound, makes and locks its directory and writes
only a private `create_new` sibling it renames over the file; and the
raw layer: the complete
fingerprint of `sys.rs`, its syscall and flag values, its two
function-only allowances, the single instruction and adoption sites, that
the crate root denies `unsafe` and declares the module private, that
`wayland` and `clipboard` are its only callers, the transport through
exactly five wrapper calls (the poll over two readable-only entries among
them) and the clipboard's destination owner through exactly five status
calls, each at one site, that the module names no terminal request,
session call or signal mask, that no production module calls the test
support (the client's `unconfigure` and `input_mut`), and that the client is the toolkit's one
consumer of Wayland rights, through the pinned keymap and format table
readers with their size and regular-file checks and the send that hands
its right on. A socket pair checks DMA-BUF negotiation, transfer of the
one plane descriptor, callback and release, global withdrawal and SHM
fallback. A stand-in file exercises transport only.
For the terminal the toolkit pins all four public reexports and the
absence of a PTY module. Prose cache and renderer tests share one
test-only font encoder mount in td-widgets. The widget confinement
suite pins the renderer and model to their exact specification mounts
and checks all four modules for purity. No environment,
filesystem, network, process, clock, I/O, embedded file, path mount
or nested module enters their production code. The model mounts
`vt_spec.rs` only in tests, and only that specification mounts the
engine's SHA-256. The terminfo tests read the model source to check
the graphics character map.

`control`'s in-file tests are td-editor's framing tests moved: every frame
split and single-byte delivery, truncation, zero/oversized/trailing frames,
the poisoned decoder, the envelope grammar with ID recovery and the lift
into a consumer's error type, the scalar and hex codecs, both response
lines, and arbitrary bytes as headers and as framed payloads.
`control_socket`'s kernel tests moved intact: they connect through the
requested pathname, exchange bounded bytes, check nonblocking and
close-on-exec flags and mode/owner, preserve every existing endpoint class,
reject symlinked/unowned/nonprivate/untrusted ancestors, exercise
replacement-name and renamed-parent cleanup, and prove through a
deterministic publication hook that a replaced visible parent refuses and
only the pinned candidate is cleaned. They create 0700 fixtures under
`/tmp`; the crate's `trusted-test-root` declaration gives them a private
caller-owned root inside the gate's namespace, where the unmapped host root
would otherwise refuse publication. These are transport-ownership tests, not
a consumer's endpoint or an adversarial same-UID race proof.
`control_worker`'s tests moved with a toy `Parse` type in place of the
editor's requests: deterministic connection tests inject time and cover
bytewise input, complete and truncated frames, refusal IDs, late extra
requests, full queues, abandoned jobs, invalid response sizes, and expiry
while reading, awaiting the consumer or blocked on output, with a separate
pre-output expiry test independent of socket-buffer tuning, plus large
draining replies, retry classification, idle pacing, liveness before
dispatch and explicit thread-error propagation; real Unix-socket tests cover
a framed round trip, admission backpressure with continued client progress,
shutdown cancellation and owned endpoint removal. `replay`'s tests drive the
runner bytewise through consecutive frames, EOF between frames, partial
headers, bad lengths, short bodies and a refused reply.

`tests/driven.rs` drives the seam end to end through a toy consumer, a counter
with a four-row action table, a two-line composition and one verb of its own:
the table's grammar (each refusal of `check` by message, `bound`, the aligned
`help`), every generic verb and its refusals in the envelope (the consumer's own
codes among them, and a code of its own marking whatever reached it, so the
router's refusals are told from the consumer's), the text read back with an
overpainted cell, a wholly clipped glyph, a fill over a row and over one cell, a
surface smaller than the text, one narrower than a cell and one taller than the
text, the frame digest stable across identical states and moved by a change, its
pages reassembling the RGB rows exactly and the largest page framing under the
ceiling, the whole seam behind the replay runner, and `Payload` behind a live
worker, a malformed frame refused on the worker's thread and the rest answered
on the turn.

`tests/window.rs` drives the widget window against a scripted peer: the
binding delivering the default surface, configure laying the surface
out, keeping it through a zero axis, a refused extent and a repeated
extent, and the close request delivered again while the handler
continues and closing the window when it quits; the frame presented from
the handler's paint into a raster over the surface, clean until a
redraw, the buffer reused once released, every buffer busy asking for no
paint and leaving it dirty, and the title sent when it changed, ahead of
the frame when one follows and alone when none can; presses arriving as
the keymap's chords, plain and with modifiers, marked when the repeat
clock made them and not after the window closed, a bare modifier
nothing, focus following the keyboard and a handler quitting on a chord;
the left button's press at the pointer in surface pixels rounded down,
motion while held a drag signed past the edge, a second press while held
nothing, the release where the pointer is, motion without the button no
input but `Handler::motion` on a change, ended by a press and told again
at its release, ended by leaving and the pointer capability going and
begun again by entering, ended by the key list opening, by a key or a
poll, and told again at its closing, and a stray release nothing, the
right button's press a `Context` at the pointer and its release nothing,
its press while the left is held or the key list is open nothing,
leaving or losing the pointer while held a cancel with no release after
it, a handler quitting on that cancel hearing nothing of the resize that
made it nor of anything after, and Shift under a focused synchronized
keyboard extending the press; wheel frames in cells; the poll and wait
each turn, the keyboard capability's loss as focus loss once; and the
whole loop over a socket.

For a picture paste `tests/window.rs` holds: no selection and a
selection of text alone refused as `NoImage` with `has_image` false; a
selection of text, a JPEG, a PNG and another picture asked for its PNG,
its bytes, not text, arriving whole as `PasteImage` with that MIME; a
text paste after it asking for text and arriving as text; a JPEG alone
asked for and delivered in its own spelling; a picture paste cancelled
by focus lost followed by a text paste that arrives as text; and a
picture past `MAX_IMAGE_BYTES` a notice and no input, where text's
budget is the smaller; the transfers driven by a writer thread and
idle turns at a held clock with a real pause between them, so a loaded
runner only waits longer. `tests/clipboard.rs` holds a picture of
exactly `MAX_IMAGE_BYTES` arriving whole in no more capacity than that
after an odd first read, one byte more refused, and bytes that are not
UTF-8 a picture's and text's failure. `data`'s unit
tests hold the two picture spellings kept in any case, the first
kept, PNG preferred and neither taken as text, and none on a retired
offer.

`tests/window.rs` also presents the corner composition, whose glyph
the window executes through a typeface's fitted face when it is given
one, exactly as a raster with that face paints it, and a prose glyph
beside it drawn through prose faces when the window is given them,
exactly as a raster lent them paints it, and as a cell glyph without.

The widget confinement test covers `control.rs` and driven dispatch.
`tests/confinement.rs` holds `window.rs` among the adapters, keeps
`driven.rs` in the pure set and the three adapters in
the inventory, and carries td-editor's pins over the moved modules: the
socket's open flags, path and identity constants, procfs reads, mode and
identity checks, and the absence of `connect`, environment reads,
canonicalization, a fixed overflow number and the trusted-root variable;
the worker's thread name, its slot, buffer and deadline constants, its
bounded channels and nonblocking operations, `R::parse_owned` as its sole
parse site, and the absence of blocking reads, writes and receives; and
the runner's ceiling check, its two exact reads and one framed reply.
The socket's `/proc/sys/kernel/overflowuid` literal is excluded from the
raw-module identifier count by name, as td-editor excluded it. The
consumer-level conformance, td-editor's request grammar, refusal parity
between socket and replay, and its window's two-jobs-per-turn polling,
stays in td-editor's suites and confinement tests.

The builder discovers the crate by existing. Its gate runs `cargo test` and
all-target Clippy; a change under `td-ui/` selects each consumer's tests,
td-editor's and td-term's among them, through the reader graph, because
each consumer's manifest names the crate.

## Widget window

A Wayland client can opt into preferred integer buffer scale before registry
initialization. `present_geometry` accepts buffer dimensions and the
corresponding xdg window size in surface coordinates for a client using
buffer scale or a viewport. Existing unscaled clients pass the buffer size
as their surface size.


A program that lays the toolkit's widgets out over its surface, td-news
and td-mail with their lists and the editor core's document pane, has no grid
to draw in: it paints compositions into a raster over the surface and
reads its input in surface pixels. `window` is the window over the
client for such a program. It reexports the no_std handler contract,
input events and default dimensions from `td-widgets::window`.
Its pointer state translates decoded events into handler input and key
list actions. It remembers motion and Control hover separately across
gesture resets, including the change to no position for each.
The no_std `td_widgets::session::Session` holds the view, clipboard
transfers, client and theme for the window's lifetime. It borrows the
handler and takes one clock sample per event or turn from the host.
It dispatches the client's decoded outcomes, applies the
view's actions, delivers callbacks and updates motion before hover.
It asks the host to advance the theme or control repeat, arming a
delivered press only after its callback completes. The client supplies
pointer presence and modifiers. Only delivered presses carry a
clipboard serial.
The client gets its fixed cursor image through `wayland` from
`td-widgets::pointer`. The `Handler` names the toplevel and its
title, reads each `Input`, is polled every turn with the loop's clock,
says how long the loop may wait, says when the surface must be painted
again, and paints it whole through `paint`, which receives a `Raster`
over the frame's buffer and the `Surface` it is laid out for; a paint is
not a frame and must be repeatable. The window owns the client, the
pinned face, the pointer's position and whether the left button is held;
the handler owns everything else, and stays the caller's whichever way
the loop ends.

A handler may opt into visible text with `describes_frame`. The window
lends it a `FrameText` during `paint_described` only when the compositor
offers td_visible_text_v1 and the key list is closed. An application
using the client directly may call `present_described` or supply a
description callback to `present_dmabuf`. Both request text only
when the binding is usable. A successful
paint can provide up to 4096 bytes of UTF-8 for the new surface buffer.
The no_std registry binds the optional interface once on demand. A
withdrawn binding stays disabled even if the server reuses its name.
The no_std frame owner clears its reusable text before painting,
then sends a nonempty description immediately before wl_surface.commit.
A description error prevents that commit and callback publication.
A failed or deferred paint publishes nothing. The compositor keeps this
text alongside the buffer even outside a question session. Reuse the
readback storage and skip invisible glyphs and formatting controls.
See td-compositor/DESIGN.md for collection. A desktop search event
on the same object asks the handler for a separate bounded response.
Mail queries the live accounts' backend caches, News visits cached
feeds and td-term searches retained lines. These calls do not change
the displayed selection. Replies use the event's serial.
For td-web a separate command prefixed by U+E000 uses this event
after a fresh window read. This can change the view. The marker
is outside the compositor's ordinary ASCII search alphabet.

Widget handlers opt into native desktop actions with `desktop_actions`
and `desktop_action`. A described frame can start with `Actions N`
followed by space-separated identifiers from `NativeAction`. N is the
nonzero revision of the presented view. A caret blink alone may reuse
the revision. A pending full redraw always takes precedence over a
blink, including after an action. Event 2 on the description object
supplies a serial and a bounded request for one advertised operation.
Reject a stale revision, dirty or paused frame, open key list, hidden
description, unavailable action or invalid text. Consume the frame
before dispatch and invalidate it for repaint. The handler returns
a short receipt on the existing response path. Each app owns which
operations its views offer and how they reach its model.

Mail and News read back their clipped composition, including visible
headers, message or article text and the position of a selected list
row. Mail skips draft editors, menus, entry fields and the chooser.
News skips its log. These exclusions apply to additional text. The picture still
shows everything on the public desktop.

The vocabulary is `Input`: `Key` with the chord as the keymap spells it
(`a`, `C-x`, `S-Right`), so a handler translates it itself or hands it
to td-editor's controller unchanged, and `repeat` for a delivery the
repeat clock made; `Pointer` with the driven seam's `PointerPhase`
(`Press`, `Move`, `Release`), the position in the surface's physical
pixels, signed so travel past an edge is representable, `extend`, Shift
held at the press, and `follow`, Control held at the press, as the
keyboard's synchronized modifier state reports them while the window has
focus; `Context` with the pointer's position at a right-button press
while the left is not held and the key list is closed, so the handler
opens the context menu of what lies there (through "Shared menu
controller", whose `open_context` places it); holding the right button
is no drag, so such a menu is chosen from by a click, not by a release
over it; `CancelPointer` when the pointer leaves or the device goes
while the button is held, so the handler ends a drag without a release;
`Hover` with the pointer's position while Control is held, by that same
state, and the pointer has entered the surface (a held button's grab
keeps it entered through travel past an edge), and `None` once either
ends, delivered on a change only, button held or not, so a handler marks
the link a Control-press there would follow; `Wheel` in cell rows and
columns as `pointer::Wheel` accumulates a frame. For a wheel frame
delivered with Control held, `Handler::control_wheel` receives those
rows and columns. Its default implementation sends the usual `Wheel`
to `input`. The handler also receives `Resize` with the
`Surface` the handler lays out for; `Focus` and `Close`. Motion is
delivered as `Pointer` only while the button is held and as `Hover` only
while Control is, so a handler without drags sees no motion stream as
input until Control is held; the pointer's place while it is entered
with no button held and the key list closed goes instead to
`Handler::motion`, never an `Input`: worked out after every event, as
`Hover` is and before it, and when a poll opens the list, it is told on
a change only, and `None` once any of that ends (the pointer leaves, its
device or seat goes, the left button is held, the list opens; a context
press does not end it, the handler hearing `Context`), so a release or
the list closing tells the place again without a move; it is for what a
hover shows (a `chrome::Tooltip`), and a handler that does not take it
never sees it; the middle button's press, while the left is not held
and the key list is closed, goes to `Handler::middle` with the
pointer's position, never as an `Input`, so only a handler that
overrides it hears it, and one that does not hears nothing of it and
is unchanged; a second press while held, a release without a press,
the right and middle buttons' releases, their presses while the left
is held or the list is open, and every other button are nothing.

The no_std `td_widgets::window::Frame` keeps the last accepted surface,
the redraw flag and the pause that follows a deferred frame. It checks
both axes together and uses the accepted surface for every omitted axis.
The window handles the compositor callback that ends the pause.
`View::draw_in` checks readiness and sends the title before painting
through the host `Presenter`. A missing buffer keeps the frame dirty.
On the first deferral the no_std session cancels repeat, ends a drag,
drops a pending paste and updates motion and hover. Only an unobscured
submission reaches `Handler::frame_submitted`. The
no_std `Painter` holds the pinned font, optional typeface and prose
faces. It validates the pixel buffer before invoking the handler and
draws the key list over the result only if the handler succeeded.
Construction admits pinned font storage under the caller's policy.
Painting uses that call's allowance for raster diagnostics. The handler
and the font caches retain their own storage policies.

On `Bound` the no_std session sets the title and app id,
commits, and hands the handler the default `Resize`; on `Configure` it
lays the surface out for the extent (a zero axis keeps the current one;
an extent the raster refuses keeps the last surface, is reported through
`notice` and delivers nothing; the extent the surface has delivers
nothing), cancels a held button, hands the handler the new `Resize` and
acknowledges. Unchanged and refused sizes also get acknowledged.
The no_std session cancels a pending paste before delivering a close
request or focus loss. Seat removal ends the drag and releases the
clipboard before reporting focus loss.
The compositor's close request is `Close` to the handler,
which closes the window by answering `Flow::Quit` or keeps it by
answering `Flow::Continue`, to ask about what a close would lose, and
hears the request again when it is repeated. Focus is delivered as a
change only, so a keyboard that was never there is not a loss; the
no_std `View` tracks the focus reported to the handler. The
seat's removal and the keyboard capability's loss are one focus loss,
and the seat's removal, or the pointer capability's loss, ends a held
button without a release and drops the wheel's accumulation. A press
whose key repeats arms the client's repeat clock, and a turn that
drained the queue with no event parked delivers the repeat that is due
as a `Key` marked `repeat`, at most one a turn. The widget window
borrows each repeated chord from a `KEY_BYTES` buffer through
`Input::repeat_into`. It shares the same clock as the owned API. The no_std `Frame` routes
presses and repeats independently. A press can change theme or open the
key list. While the list is open, only movement through it arms repeat,
and reaching its limit ends repeat. Paused input cancels a due repeat.
The client drives the repeat clock. Only the physical press callback
receives the serial. The no_std `Turn::finish` checks for closure
before each step. It first polls the handler at the loop's clock, milliseconds since the loop
began, and asks for a withdrawal; then it steps the clipboard transfers,
which may deliver a paste, and delivers a due repeat. A paste or repeat
delivered there reaches the handler's next poll a turn later, up to its
`wait_ms` later. The connection then waits for the lesser of the
client's wait (a hundred milliseconds, or the armed repeat's remainder)
and the handler's `wait_ms`, floored at one millisecond; a closed window
neither repeats nor polls. On `Flow::Quit` the window drops a pending
paste and cancels any send before closing, including when the poll or a
paste delivery ends the turn. Only an explicit withdrawal asks the
compositor to retire the source. The window delivers no further input,
including a resize after the cancel it quit on or focus loss after a
seat's removal. The surface is presented when the
handler says it needs a redraw or the window's own state changed, once a
frame can be presented, into a raster over the pool file at the surface's
own stride; the handler paints only into a buffer, so a frame refused by
the client (every buffer busy) asks for no paint and leaves the window
dirty until one is back. A paint that fails ends the loop with its
error, as a program that cannot paint its surface has nothing to show;
the refusals the loop absorbs are the extent's and the frame's. The title
is read before every attempted present, which is when the window is dirty
and a frame can be presented, and sent then when it changed, ahead of the
frame's commit when a frame follows and alone when none can; a retitle
made while painting rides the next attempt. The no_std `Title` cache
reserves room before asking the host to send a changed title and records
it only on success. It retains capacity across changes and sends the
initial title even when empty.

The no_std `td-widgets::clipboard` module owns the text payload, its
size bound, the clipboard trait, refusals and both the headless and
window adapters. `WindowClipboard` borrows the transfers and the device
for one callback. It admits the receiver before opening the pair and
retains the reader only after a successful request. The host device
opens endpoints and issues requests with the borrowed peer.
The editor and rich text model use that same bound. The toolkit
reexports these through `clipboard` and `window`. The window implements
the transfer over its display connection, reached through the
`Clipboard` handed it with every input. `copy_owned` accepts `OwnedText`,
whose backing retains its caller's budget. Up to 80 bytes fit inline,
without allocating; cloning copies that fixed value. As with `SmallText`,
inline storage belongs to its containing value, not a separate heap charge;
the window keeps at most one source and one active send. Longer text has exact
byte capacity and a shared control block, both charged to the budget.
`OwnedText::from_pieces` measures before gathering and refuses above
the lesser of its caller's limit and `MAX_BYTES`; `copy` accepts a borrowed
string under the same bound. Its iterator must repeat the same pieces and
its implementation, like other caller callbacks, is outside the allocation
guarantee. A changed iterator cannot exceed the measured capacity. Clones
are checked and allocation-free, and no conversion to an uncharged Arc is
available. Payload construction has a strict source allocation guard.
The no_std `td_widgets::clipboard::Offered` checks device, focus, press
serial, send state and length before publishing. Local refusal preserves
the offer. A failed publication drops it. An accepted send acquires a
separate owner and a busy source drops the next endpoint unopened.
The no_std session starts and steps a host `Destination` and cancels it
on withdrawal or device loss. The destination keeps the accepted text
throughout the send, including after source cancellation. Release,
withdrawal, replacement, completion and errors drop their respective owners.
The legacy Arc entry points share the no_std `td-widgets::transfer::Sender`
with budget-owned text. It advances by bytes, including across partial
UTF-8 writes, and asks the host to restore the endpoint on success or
failure. Cancel and drop remain the host's responsibility. Custom
clipboard adapters default to `UnsupportedOwnership` for an owned copy until
they explicitly support retaining it; `NoClipboard` returns `NoDevice`.
Outgoing errors use nonallocating I/O error kinds or OS errors. If restoration
also fails, its error takes precedence. Window send notices are static.
Clipboard ownership does not fund Wayland framing or incoming paste
storage. Those have their own reservation policies.

`copy` offers a text as the
seat's selection at the serial of the key or button press being
delivered, the window focused, the data device live, no earlier copy
still being sent and the text within `clipboard::MAX_BYTES`; it refuses
otherwise with a `Refusal` that says which, and a copy asked outside a
press (from a poll, a repeat, a paste or the button's release) has no
serial and is refused. A press serial belongs to its handler callback
alone. Opening the key list can deliver a nested pointer cancellation,
which gets no serial. The text is kept behind
the live source. The no_std `Transfers::event` consumes clipboard events
with the send endpoint supplied by the host. Each `wl_data_source.send`
the client hands on begins
an `Outgoing` over its right, a send arriving while one is pending
drops exactly its right, the source's cancellation drops the text (a
send already begun keeps its own), and the device's release with its
seat or its manager cancels the send and drops the text. A handler takes
its copy back through `Handler::take_withdrawal`, an edge asked after
every input and after every poll. Each turn polls the handler, and asks,
before it steps a transfer, so a lock decided by a timer withdraws a
copy before that turn writes any of it; a quit in the same poll
withdraws before the window closes, and a closed window is not asked.
On a request the window cancels a send in flight, drops the text and
destroys the live source, which clears the selection while it still
names that source. Destroying needs no serial, so a poll can withdraw.
Bytes a send already wrote cannot be recalled; a paste in flight is
untouched, and the compositor's later sends to the retired source drop
their rights. `paste` asks the selection for its text over a fresh
private endpoint when the device is live, the window focused, the
selection offers text and no paste is pending; the text arrives whole as
`Input::Paste`, delivered from the end of an idle turn, one whose queue
was drained, so a focus loss, a selection change or a close request
still queued behind it is seen first. A paste in flight is dropped, with
a notice, when the selection changes, when focus is lost, when the device
goes, when a copy replaces the selection, or when the compositor asks
the window to close (a handler that keeps the window asks again).
`paste_image` asks the selection for its picture in the same way, when
it offers `image/png` or `image/jpeg` (PNG preferred, in the spelling
announced), refused as `NoImage` otherwise; the bytes, undecoded and at
most `clipboard::MAX_IMAGE_BYTES` (32 MiB) in a buffer grown fallibly
and never past that, arrive whole as `Input::PasteImage` with the MIME
the receive named, kept with the transfer, under the same rules.
The no_std `td_widgets::clipboard::Paste` checks authority, occupancy
and availability before opening an endpoint. It retains the image MIME
with that endpoint until completion and drops both on failure or
cancellation. The no_std `td-widgets::transfer::ReadPump` owns the clock,
read budget and terminal states for both buffered transfers and
`clipboard::TextReader`. The latter checks the consumer's intent on
each pending turn and forwards chunks directly to its admission callback.
The no_std `td-widgets::transfer::Receiver` admits its scratch and payload
through caller reservations. The no_std session steps a host `Reader`
and delivers a complete payload without a press serial. The toolkit
supplies the socket, clock values and unlimited attempts. A failed reservation discards the
prefix and reports an out-of-memory error. Only a
handler that asks for a picture receives one; decoding is the
handler's, the toolkit holding no image format. Both
transfers follow `td_widgets::window::Turn`. The no_std session implements
`TurnTarget` over the host clock, repeat and wait operations. Each turn schedules a poll, a
paste, a send, an idle turn's repeat and finally the wait calculation.
A busy turn steps only expired transfers. Closing the window stops that
sequence and skips the redraw query. The wait is at least one millisecond
and at most ten while either transfer is pending. Failure or expiry is
a notice, never a partial text. A request the connection refuses (the
source's requests, the receive) is refused to the handler as no device
and ends the loop with the connection's error once the input is handled,
as the editor's window ends on it; a paste's private endpoint the process
cannot make is a refusal with a notice, and the window goes on, as the
editor's does. The window renders paste failures in fixed storage,
preserving the transfer's reason and using the OS code or error kind
for I/O failures. Other consumers still receive `io::Error` from
`Incoming`. The tests pin the copy's requests and its text crossing
the send's right, the paste's request and its text arriving as an input,
each refusal (including a simulated endpoint failure), the idle-turn
admission, the cancellations, the seat's
removal, and the refused request ending the loop. Withdrawal tests cancel
a send short of its text from a poll and destroy the source, leaving
the window no copy of the text; destroy it at once from the input that
copied; write none of a short secret whose send is pending when an idle
turn's poll locks; withdraw before closing when that poll also quits;
send nothing with nothing offered; and do not ask a closed window.

A handler clears the frames the window keeps through
`Handler::take_scrub`, an edge asked with `take_withdrawal` after every
input and every poll, as a lock does. The client zeroes the raster's
pixels with their spare capacity and every buffer the compositor has
released at once, and a buffer still attached when the compositor
releases it; nothing is presented for it, and the next frame is painted
as usual over a zeroed buffer. The request does not repaint: an
attached frame is released, and so zeroed, once the handler's next
frame replaces it, so a handler clearing what it shows also asks a
redraw. A buffer still awaiting its release when the window closes is
zeroed then, as best it can be, since a closing window reports no
error. A scrub attempts every released buffer and marks every attached
one, reporting the first failure. A failed zeroing remains pending
for another scrub or best-effort retry on close and on buffer drop,
including when an error ends the event loop. A failed clipboard request
still permits local withdrawal and scrubbing after the callback,
without another write to the failed connection. A refused withdrawal
ends the loop only after the scrub. A scrub error takes precedence over
an earlier request or withdrawal error. The backing files are the consumer's
directory's: a consumer showing secrets gives a memory-backed one. What
the compositor copied of a frame, a buffer retired by a resize before
the request, and the pixel vector's earlier allocations, freed when a
larger frame grew it, are beyond the window. The scrub tests check a
released buffer zeroed at the request, an attached one only at its
release, the pixels zeroed, nothing done unasked, a request made by an
input as well as by a poll, a pending buffer zeroed when the window
closes, and a closed window not asked.

The window paints in a theme (see "Themes" below). `with_theme_file`
reads the theme a file names and keeps the window's choice there; `run`
gives it the program's file under the configuration home
(`theme_file::host_path` for the handler's `app_id`), and a window made
with `new` alone paints in `SAND` and keeps nothing. A file that cannot
be read, or names no theme, is `SAND` with a notice. `theme::CHORD`,
`F12` with no modifier, is the window's own: the press moves it to the
next theme, marks it dirty so the next frame is painted in that theme,
and writes the file, a failed write being a notice; the handler hears
neither the press nor a repeat of it, as no repeat is armed, and `S-F12`
or any other modified press is the handler's. No consumer binds the
chord and no editor key profile does; td-agent's `C-S-t`, the key first
proposed, is why it is a function key. The tests pin the chord kept from
the handler, the frame repainted in the next theme's paper with the
handler's own colour passed through, the file written and read back by a
later window, a held key not repeating, `S-F12` delivered, and a file
naming no theme starting the default with a notice.

`keys::CHORD`, `F1` with no modifier, is the window's too: it opens the
key list over the frame (see "Key list" below), asking the handler's
`keys` for its sections then and ending them with `keys::window`. While
the list is open the window keeps every press but `theme::CHORD` from
the handler, the list taking its reading and closing keys and a held key
repeating there while it moves the list; a drag under way when it opens
is cancelled, so its motion and release are the list's and reach nobody;
a left-button press closes the list and reaches nobody else, a right
one is nothing, and with
nothing held the release after it reaches nobody either, and a key held
through it stops repeating; the wheel scrolls it. A handler's own help
key, or a press on its `keys::BUTTON`, opens the same list through
`take_show_keys`, an edge asked after every input and every poll as
`take_withdrawal` is; a closed window opens nothing. A handler sets that
edge from the live pointer or the physical keyboard only, never from its
control socket or a replay. The lines are laid out at the panel's width
when the list opens and again when the surface changes, and the first
shown line is held to the last page before each paint. The widget view
admits the replacement layout before accepting a resize. A storage
refusal reports a notice and retains the previous layout, extent and
redraw state. The window still acknowledges the configure. The
handler supplies its sections under its own storage policy. The list is
painted after the handler's paint, into the same raster, so it is in the
window's theme; a surface with no room for it shows the handler's frame
alone while the list keeps the keys until it is closed, and closing it
drops its lines and paints the frame again. The test pins `F1` kept and
the list open, its title bar painted over the handler's frame and the
frame in the margin, a reading key and its repeat scrolling it, a
handler key reaching nobody, the wheel scrolling it, `F12` still moving
the theme, a left press closing it with neither it nor its release
reaching the handler, the frame painted again and a reading key held
through it repeating nowhere after, `Escape` closing it, the handler's
key opening it from its top through `take_show_keys`, `F1` closing it
unheard and the frame painted again, and a drag cancelled when the list
opens with its motion and release reaching nobody.

## Key list

`keys` is what a program's keys look like to the person reading them:
sections of rows, each row the keys spelled as td-ui's keymap spells its
chords (`j/Down`, `C-x C-s`, `1..9`) and what they do, a row with no
keys a sentence of prose, or with no description either a spacer. A
program owns its rows: one whose bindings live in a table derives its
rows from that table, and one whose bindings are code lists them beside
it. Nothing checks a row against the program's bindings; `check` holds
its spelling and style. The toolkit reexports `spelled`, `SPACE` and
`WORDS` from `td_keyboard::shortcuts` so the grammar runs alongside
the translator without a display or heap storage. The same module
supplies `Row`, `row` and the section check. It streams diagnostics to
the caller in row order. The toolkit's `check` and `check_style` collect
them into their existing lists of strings.

The spelling is the keymap's, so a key reads as the chord a program
matches:

- a chord is the prefixes `C-`, `M-` and `S-`, in that order, then a
  key: a name the keymap emits (`Return`, `Escape`, `Tab`,
  `Backspace`, `Delete`, `Insert`, `Home`, `End`, `PageUp`,
  `PageDown`, `Up`, `Down`, `Left`, `Right`, `F1` to `F12`, read from
  the keymap's own table through `keyboard::is_command`), `SPACE` (`Space`,
  which the keymap spells `" "` unmodified and `Space` under `C-` or
  `M-`), or one printable ASCII character as itself (`j`, `?`, `G`). As
  the keymap spells them, `S-` with a character needs `C-` or `M-`
  beside it, since Shift alone types the shifted character, and a
  letter under `C-` or `M-` is lower-case;
- alternatives join with an unspaced `/`, each written out whole
  (`Tab/S-Tab`, `C-c/C-x/C-v`); the `/` key unmodified stands alone as
  a whole cell, so no `/` is read two ways;
- a sequence joins chords with one space (`C-x C-s`, `s y`), and a
  range is `A..B` of two chords (`1..9`, `C-1..C-9`);
- what is not one key is one of `WORDS`, as a whole alternative:
  `a character`, `characters`, `any other key`, `click`, `C-click`,
  `S-click`, `double-click`, `drag`, `wheel`, `arrows`, `S-arrows`,
  `C-arrows`. The list grows only for a row that needs a word.

A description is written as its source keeps it, for its other readers
(CLI help, a control socket's `actions`, an export). The no_std
`td_draw::cells::sentence` yields its displayed characters, which
`keys::sentence` collects. The first is upper-cased when it is a lower-case
ASCII letter and a `.` appended unless it ends in `.`, `?`, `!` or `:`.
A description must not start with a lower-case key name or variable
(`p and P push`, `n of its m`), since the list capitalises it; a first
word of one letter other than `a` is refused. A section's title starts
with an upper-case letter.

`check` returns one problem per bad cell, naming its section and row: a
keys cell `spelled` refuses, a row with keys and a blank description, a
description whose first word is one letter other than `a`, or a title
not starting with an upper-case letter; a row with empty keys is prose,
or with an empty description a spacer, and is held only to its first
word. `check_style` is the same without the spelling, alternatives still
joined by an unspaced `/`, for a program whose rows show its own menus'
spelling: td-editor's key profiles, which keep `Ctrl+N` or `C-x C-s` as
their menus show them. Each program's tests are to run one of them over
every list it shows, as their landings follow increment 37.

`lines` adds the section titles and blank separators. The no_std
`td_draw::cells::KeyLayout` yields each indented row as lines of
characters. It pads keys to the widest key label across all sections,
up to `MAX_KEYS_COLUMN` cells. A longer label only reduces the space
available for its own description. Wrapped lines start under the shared
description column. A description wraps at whitespace, splitting a word
only when the word alone is too wide. The wrap width is at least
`MIN_WRAP` columns. A narrower panel clips the result. Every list
ends with `window`, the window's own `F1` and `F12`.

`Section::new_in` and `lines_in` admit row and line storage, including
each line's UTF-8 bytes. `Overlay::open_in` and `lay_out_in` build the
replacement before changing the current list or scroll position.
They report storage refusal to the caller. The convenience methods
`open` and `lay_out` retain the previous overlay on refusal. The
infallible section and text helpers fall back to empty rows or text.

The toolkit reexports `Help`, `Step` and `CHORD` from the no_std
`td_keyboard::help` module. `Help` tracks whether the list is open and
its first shown line.
`Escape`, `q`, `?` (the help key of the programs that have one) and
`CHORD` close it; `j`, `Down`, `k`, `Up`, `PageDown`, space (the
keymap's `" "`), `PageUp`, `Home`, `g`, `End` and `G` scroll it, held so
the last line stays on the last row, as `clamp` holds it when the page
or the lines change; any other key is kept from the program while the
list is open, so a key read while looking up keys does nothing behind
it. `Panel` places it `MARGIN` cells in from the surface's edges and at
most `MAX_COLUMNS` cells wide, centred, with a one-pixel border at the
scale around a `ROW`-tall title bar in the selection's colours, `TITLE`
at its left and `TITLE_HINT` at its right where it fits beside the
title, and chrome's `List` under it: no row is selected, and a section
title's row is left blank there and its title painted in `ACCENT` where
the list puts a label. `columns` is the cells a line has there. `None`
when the surface cannot hold the title bar and one row.

`Overlay` is the list as a window keeps it: `open` with the program's
sections, which it ends with `window`'s, laid out for the surface;
`lay_out` again when the surface changes, which holds the first line
to the new page; `key`, `press` (a left-button press, which closes it
as `Escape` does) and `wheel` while it is open, which keep nothing and
move nothing while it is closed; `close`, for a window that ends it
itself; and `emit` last over the frame, which holds the first line to
the page first and paints nothing when the surface has no room for a
panel. The window decides when the list opens and what it keeps from
the program, and every window routes alike, as the widget window does
(see "Widget window"):

- the physical keyboard's unmodified `CHORD` opens it, and the
  keyboard's chords go to `key` while it is open, `theme::CHORD`
  excepted; nothing from a control socket or a replay reaches it;
- the program hears no keyboard chord while it is open; focus,
  resizes, the close request and, in the widget window, Control's hover
  still reach it, as does anything its own control socket drives;
- a held key repeats only while `key` answers `Moved`, and a repeat
  that does not move the list is cancelled; a reading key at an end
  moves nothing and answers `Kept`, so a key held there stops; a key
  that opened it arms no repeat;
- opening it ends a drag under way; a left-button press while it is
  open goes to `press`, which closes it, and reaches nobody else, and
  the release after it reaches nobody either; a click that closes it
  cancels a held key's repeat; a right-button press while it is open
  reaches nobody and leaves it open;
- a program may open it from the pointer too: a bar's or strip's
  button labelled `BUTTON` (`Help`), an item `ITEM` (`Keys`) in a
  menu named `BUTTON`, whose shortcut shows `CHORD`, or a press on a
  status or footer row while it shows a hint naming `CHORD` whole; the
  list's sections gain no row for that entry, `window` already listing
  `CHORD`. Only the live pointer or a physical-keyboard menu choice
  opens it so; a control socket, a replay, a preview or a render check
  never does, and in the widget window that is the rule for
  `take_show_keys`;
- wheel rows scroll it while it is open, columns are dropped;
- a resize calls `lay_out`;
- every step but `Kept`, and every wheel scroll, is a frame to paint,
  and `emit` is the last thing painted, in the window's theme; a
  program's own previews and render checks never show it.

The tests pin the lines (titles, padding, the ceiling, the window's
section last, wrapping and its floor, descriptions as sentences,
trimmed, with their sources kept), `check` passing each form of the
spelling, the words and td-ui's own rows (`window`,
`confirmations::KEYS`) and naming each bad cell of each kind, a
one-letter first word named in keyed and prose rows by both checks,
`check_style` skipping the spelling, every chord the supplied td and US
keymaps emit passing `spelled` with every key name reached and names
beyond the keymap's refused, every reading and closing key with the
clamp at both ends, `clamp`, the wheel, a kept key, the hint naming
`CHORD`, the overlay's opening, laying out again, scrolling, clamping as
it paints, closing on `press` and emptying on close, the labels, the
panel's place, title bar, hint left out on a slim panel and accented
titles, the lines fitting its columns, nothing painted outside its
frame, and no panel on a surface too small.

## Themes

A theme gives each role the shared palette names its own colour: paper,
ink, chrome, border, the selection and the unfocused one, line numbers,
the misspelling ink, the panel's selected row and disabled ink, the
three status inks, and the ground of the person's own bubble in a
message list. `KEYS` lists the palette's colour for each role and
`Theme::colors` the theme's, in that order. A raster given a theme maps
every draw before executing it: a colour equal to a key, its top byte
ignored, becomes the theme's for that role with its top byte kept, and
any other colour passes through, so an article's or a chart's colours,
td-dua's treemap and a handler's own fills are left as given. The map is
by value: a handler's own colour that happened to equal a key would be
recoloured, so one that must stay as given avoids the fourteen keys;
none in the tree does today. `SAND`'s colours are the keys, and a theme
whose colours are passes every draw through unmapped. A glyph's ink and
background are mapped before the raster derives the medium fringe or
blends an outline's coverage between them, so the fringe is the theme's.
No widget derives a colour of its own from the palette; one that did
would escape the map, and the map's tests would not see it.

The themes are `SAND`, the palette as it is and the default; the light
`HARBOR` (blue-grey), `MOSS` (green) and `ROSE` (blush); and the dark
`DUSK` (blue-slate) and `EMBER` (warm brown). `Theme::prefers_dark` identifies
those two dark themes. The window calls `Handler::theme_changed` after
advancing the palette, even when saving fails, before polling the
handler. A client needing its palette before launch can pass the
choice returned by `Kept::host` into `run_with_kept_theme`.
A dark theme's selection
and status inks are light, since selected text and a banded status row
are drawn in paper over them. Each theme is held, by test, to WCAG
contrast floors at or under the default's own for the pairs the widgets
draw: ink on paper (7:1), on chrome (6:1), on the panel's selected row
and on an unfocused selection (5:1); paper on the selection and each
status ink on paper (4.5:1); line numbers on paper (3:1) and on chrome,
and disabled ink on chrome (2.8:1); borders on paper (1.6:1) and chrome
(1.4:1); disabled ink on paper (3.4:1), the panel's disabled button, and
on the selected row (2.3:1); and the message list's tone inks, the
selection and the misspelling ink on chrome (4:1, 3.9:1), with a
status row's warning ink on chrome (3.9:1), and on the
selected row (3.1:1, 3:1), and line numbers on the selected row (2.3:1);
and on the person's own bubble, set off in hue from chrome, the others'
bubble, ink (6:1), line numbers (2.8:1), the selection, the misspelling
ink and the status inks, which the tones are (3.9:1), and the border a
lit icon is (1.4:1).

A program's theme is kept in `FILE`, `theme`, in its own directory under
the configuration home: `$XDG_CONFIG_HOME/<app_id>/theme`, else
`$HOME/.config/<app_id>/theme`, a relative or empty value ignored
(`xdg::dir`), which for td-news and td-mail is beside their
`config.toml`, found by the same rule. Under the application jail that
home is the application's own private configuration directory
(`applications/packages.md#writable-state-stays-in-the-home-directory`),
so a jailed program's choice stays in its state. An `app_id` that is not
one plain name of ASCII letters, digits, `-`, `_` and `.` up to
`MAX_APP_ID`, not beginning with `.`, has no file. The file holds the
theme's name and a newline; a reader takes at most `MAX_FILE_BYTES` of a
regular file, checked before the nonblocking open and again once open,
and ignores surrounding ASCII whitespace, so a hand-edited name is read.
The no_std theme model shares the font reader's metadata checks and
reads into fixed storage with one extra byte to reject growth past the
limit. It reserves the replacement
path before directory changes. It remembers the destination after
a failed load and advances the palette even when saving fails. Error messages use fallible storage and include the OS code
or error kind for I/O failures.
A write makes the directory (0700, as the base directory specification
asks of a directory it makes) when missing, locks it, and renames a
flushed private sibling (0600, the file's name and `.new`, a crash's
stale one removed first) over the file, so two instances of one program
never share the sibling and either choice is whole; the lock is tried,
not waited for, so a write while another holds it is a notice and the
next press tries again. The write lets the lock go with an unlock, not
by closing the directory, since a child another of the program's
threads forks meanwhile would keep it until that child execs. A link at the file's path is replaced, not
followed. The write is synchronous on the window's thread, one small
file per press. A user may write the file by hand; there is no other
configuration.

A program with a window of its own keeps its theme in a `theme_file::Kept`
as the widget window does: it loads its file with `Kept::host` for its app
id when its live window opens, paints that window's rasters `with_theme`,
and takes `theme::CHORD` from the keyboard's own key event, before its
dispatch and never from its control socket or replay, moving the theme
with `Kept::advance`, reporting a failed write as it reports any notice,
and drawing the whole frame again. td-editor, td-setup, td-photo and the
task manager do; the live installer wizard runs without a home, so its
`Kept::host` finds no file and F12 keeps none. Their previews, render
checks and in-process tests paint in `SAND`. Two programs do not. td-term draws its own fixed terminal
palette, not the shared one, and the programs it runs own F1 and F12, so
it has no theme. The portal's file chooser runs as the portal's service
account, whose home is the portal's runtime directory, and reads raw key
codes so no keymap can remap its keys; it keeps `SAND`, which the image's
chooser proof pins.

## Shared action button

`chrome::Button` paints a bordered paper action with selected and disabled
styling, using the shared text and palette: a `BORDER` bezel one scaled
pixel wide around a `PAPER` face, `SELECTED` with `PAPER` ink when
selected, `DISABLED` ink when disabled, the text a cell in and centred in
the height (four pixels down in a `ROW`-tall button). It accepts a
nonempty rectangle fully inside the surface; its hit test uses that exact
rectangle. Rendering clips both text and borders to damage and allocates
nothing. The consumer owns focus, enabled-state hit policy and matching
press/release activation, as with the other chrome geometry primitives.
Scale 1-4 pixel tests cover bounds, focus/disabled colors, the centring
and partial repaint equivalence.

`emit_hinted` is `emit` with a hint under the caption when one is given
(a chord, while a consumer shows its shortcuts; an empty one is none):
the caption lifted four pixels, a band of the face's colour five pixels
tall from seven above the foot (over the second row of the caption's
descenders, which a strip's button, `ROW` less its margins, has no room
for beside a hint), and the hint on it in the hint face (`hint`),
`LINE_NUMBER` ink on an enabled unselected button and the caption's own
ink otherwise, centred under the caption, from a pixel in from the bezel
when the hint is the wider, a mark the bezel would cut left off. On a
strip's button the caption's capitals then end a pixel above the hint,
which ends a pixel above the bezel; a `ROW`-tall button has three rows
between. With no hint it is `emit` exactly. Its test pins the lift, the
band, the marks' places and inks, the wider hint's marks left off, the
pixels and the plain and empty equivalence at scales 1-4.

`chrome::Buttons` is a strip of them on a band at a `y` the consumer
chooses, across the surface (`new`) or on a given left and width
(`in_band`): the buttons from cell one, each its label's cells and a
cell each side (so the first label starts at cell two), one cell between,
inset `BUTTON_MARGIN` (2) pixels above and below each `ROW` so two strips
stacked keep their bezels apart; the band fills `CHROME` behind them. A
button its row cannot hold whole starts the next row, so a band too
narrow for its buttons on one row wraps rather than cuts and is as many
`ROW`s tall as that takes (`rows`, one at least; `rect` is the band);
`end` is the x after the last button on its row and that row's top, for
what a consumer lays after them. A button wider than a whole row is
neither painted nor a target and takes no room. The rows are the labels'
on the band's width whether or not the surface holds them: a button on a
row past the surface's foot, or whose geometry leaves the integer range,
has its place (and `end`) but is neither painted nor a target, so a
consumer laying past the last button checks it was held; the layout is
one pass over the labels (`buttons`). `emit` takes each
button's `(selected, enabled)` in label order, a state it runs out of
painting an enabled unselected button; `emit_hinted` takes the hints
too, in label order, `None` or one it runs out of being no hint
(`Button::emit_hinted`); `hit` answers the button whose own
pixels hold the point, the gap and the margin none. A consumer that wants
one selected at a time (a mode or a filter strip) selects one; the strip
itself imposes nothing. Its test pins the geometry, the hit rule, the
draw stream and the pixels at scales 1-4, a descender's lowest row inside
the bezel, partial repaint equivalence, damage off the band painting
nothing, a last button wrapped to a second row and hit there, a band on
its own left and width wrapping to three rows, a button too wide for a
row left out, a band at the surface's foot and past the integer range,
and an empty strip.

## Shared tooltip

`chrome::Tooltip` is a line of text naming what lies under the pointer,
painted last over everything else: a `BORDER` bezel one scaled pixel
wide round an `INK` face, the text in `PAPER` a cell in and three pixels
down, so it reads apart from the chrome under it. `place` puts it for an
anchor inside given bounds and the surface: a scaled pixel below the
anchor when it fits inside the bounds there, else as far above when it
fits there, else nowhere, so an anchor scrolled out of the bounds has
none; its left edge at the anchor's, moved left to stay inside. It is
its text's scalars, at most `TOOLTIP_CHARS` (80) and the rest left off,
and a cell each side wide, and a cell and six pixels tall; an empty
text, or one the bounds cannot hold, has none. The consumer owns when it
shows: a hover's delay runs on its clock, from `Handler::motion` (see
"Widget window"), and a press, a key or the pointer's leaving its anchor
ends it. Rendering clips to damage and allocates nothing. Its arithmetic
is checked, so an anchor at the integer range's edge has none rather
than overflowing. `emit` is given the text it was placed for; a longer
one is clipped to the box. Its test pins the placement under, over and
moved in, the cut, the none (no text, no room, anchors above, below and
far off the bounds, at the range's edges), partial damage, the bezel and
face, and the text's first glyph and ink at scales 1-4.

## Shared slider

`chrome::Slider` is a horizontal slider in a rectangle the consumer
chooses: a `BORDER` track one scaled pixel thick through the middle and
a knob `KNOB_WIDTH` (12) font pixels wide, the rectangle's height less
`BUTTON_MARGIN` above and below, so one on a `ROW`-tall band lines up
with a strip's buttons. The knob is a bezelled block in a button's
shape: a `BORDER` bezel a scaled pixel wide round a `PAPER` face, or
round the band's own `CHROME` when disabled, so a slider nothing moves
reads flat (a disabled `Button` keeps its paper; the knob is not one).
The rectangle fills `CHROME` behind both. `new` refuses a rectangle
outside the surface, narrower than two knobs or shorter than its
margins and a knob of a bezel, a scaled pixel of face and a bezel, so
the bezel always shows.

The consumer owns the value and its meaning; the widget knows `steps`,
the count of intervals, and places the knob's left edge at one of
`steps + 1` positions spaced evenly along the travel from the
rectangle's left edge to a knob short of its right, each at its nearest
pixel, `value` clamped to `steps` and zero steps one position.
`value_at(x, steps)` is the inverse a press or drag uses: the knob's
centre put under the pointer, clamped to the travel, rounded to the
nearest position, so a press past either end is that end and no pointer
coordinate can overflow it. Both directions rounding, a knob's centre
maps back to its own value whenever the travel (`travel`, the pixels the
knob's left edge can take) has at least `steps` of them; a consumer
wanting every step reachable sizes its steps or its rectangle by that.
`hit` is the whole rectangle, band included, so a press on the track
beside the knob jumps there; a drag is the consumer forwarding motion
through `value_at` and committing the value when it likes (td-photo
commits an exposure on release, painting the knob at the pointer's value
meanwhile). Draw order is chrome, the track across the travel (its ends
under the first and last knob), bezel, face, so the knob covers the
track, and every fill clips to damage. Its test pins the geometry and the
pointer mapping at scales 1-4, the draw stream, the disabled face, partial
repaint clipping, damage off the slider painting nothing, the pixels at
scale two and the refusals.

## Shared menu controller

`menus::Model` is an immutable, caller-revisioned tree of `Node` values.
Each node carries a bounded `chrome::Row` and either a typed action ID
or a submenu. Parent indices precede children; only submenus have
children, branches cannot be empty, and bar roots are labelled submenus.
Context roots are the first panel's rows. `Model::storage_bytes` exposes
owned capacities for consumer budgets; borrowed labels remain their owner's
responsibility. Construction refuses invalid
trees, more than 256 entries, more than eight open panels,
empty/control-bearing labels, labels over 256 bytes or shortcuts over 64
bytes. `Model::new_in` and `Controller::new_in` can share a reservation
allowance for the nodes, roots, labels and open path. Event handling and
painting allocate no collections.

`menus::Controller` owns the open path, enabled selection, scrolling,
placement, keyboard and pointer navigation, and dismissal. Consumers
feed explicit events and the current model revision and receive typed
outcomes; the toolkit never executes an action. Right/Activate opens a
submenu, Left/Escape closes one level, Up/Down wraps among enabled rows,
and Dismiss closes the path. Root Left/Right switches enabled bar
headers; a lone enabled header keeps its selection. Disabled header
presses and zero wheel deltas do nothing. Pointer movement into a child
retains its ancestors. An action closes the menu before emitting its ID;
release and key repeat cannot activate it again. Outside presses dismiss
and are consumed. Focus loss or resize closes all panels. A mismatched
or absent revision invalidates the menu without an action. Replacing
data otherwise requires a new controller, except that `refresh` takes a
model of the same shape (kind, parents, labels and items, which fix the
geometry) under an open menu, so availability, checks, shortcuts and
the revision change without closing it: the open path, selections and
scrolling stay, a submenu now disabled closes from its own panel down,
and a selected row now disabled loses its selection, while a complete
root with no enabled row highlights its first as opening does. It
answers `Dismissed` when that closed every panel. Another shape is
refused and changes nothing. `refresh` takes the new revision as given,
so keeping a stale menu stale is the consumer's, by not refreshing it.
Nothing outside these events dismisses a menu; the controller hears
nothing of the clipboard, and td-ui's window, which owns no menu,
cancels only a pending paste when the selection changes.
Opening a closed menu is an explicit consumer action, except for a
press on an enabled bar header.

An open or switched panel that cannot fit returns `NoRoom`; the consumer
can show an enlargement notice. `Other` consumes unhandled input without
an action, subject to the same revision check.

`Fit::Adaptive` places children rightward, then leftward, within the
surface without overlapping any visible ancestor. When neither side
fits, it replaces the parent with a child and an actionable Back row.
Panels show at most 13 rows, scrolling within the available height, and
keyboard selection reveals its row. Scrolling clears a selection that
becomes hidden, so Activate cannot choose an unseen row. Width shrinks
to the surface; fewer than three text cells or no available content row
refuses with `NoRoom`. `chrome::Panel::within` validates the complete
rectangle and whole rows, sharing panel rendering and hit geometry.
`Fit::Complete` preserves document-menu admission: a root has the
existing 320-scaled-pixel width and every row above one status row; a
too-small surface refuses without clipped actions. A fully disabled
complete root retains its first-row highlight for editor compatibility,
but cannot activate. Submenus still adapt, including wheel scrolling.
`panel` and `row_rect` expose only visible levels. Bars remain part of
the consumer's chrome; the controller emits semantic panel draws.

The editor uses this controller for its complete menus. Its data
captures application availability, checks, shortcuts and
tab/revision/key profile, recaptured in place through `refresh` when the
clipboard selection changes (td-editor/DESIGN.md). Its adapter owns
document cancellation policy and executes typed items through existing
commands; it has no private menu navigation state. td-mail's mailbox list opens a context menu of
its folder actions under its action bar's Folder label through the same
controller, in adaptive fit, the session routing keys and the pointer
to it while it is open, painting it after its frame, and closing it
when the view it was opened for goes under it.
`tests/menus.rs` covers tree and text bounds, disabled navigation,
nested pointer paths, left/replacement placement, Back, scroll/reveal,
revision invalidation, same-shape refresh and its refusals,
focus/resize, repeated input and complete-mode compatibility.
Draw-stream and pixel oracles preserve the editor's existing panel
output at scales one through four; its scene
and native input regressions remain.

## Shared confirmation dialog

`confirmations::Model` captures owned immutable request text, a typed
confirmation action and a caller revision. Construction validates before
copying and allocates fallibly: at most 256 detail entries, 4096 bytes
per entry and one MiB of detail text, plus nonempty title/action labels
of at most 256 bytes each. Control characters are refused. A source
change or drop after capture cannot change the request presented for
confirmation. `storage_bytes` on the model and controller exposes actual
retained text, container and wrapped-row capacities for consumer
accounting, excluding allocator bookkeeping. A consumer reserves its
bound before construction and reconciles actual capacity before
admitting the widget. The consumer owns any authority or descriptors
behind the action ID. `with_alternate` adds a second action with its own
label, validated as the confirmation label is, for a three-way choice
such as Save, Discard or Cancel; either action closes as `Confirmed`
with its own ID. `with_further` adds one more, validated the same way,
for a four-way choice such as Cancel, No, Yes or Yes to all; it too
closes as `Confirmed` with its own ID. `with_extra` adds a last one,
validated and closing alike, for a five-way choice such as td-agent's
approval card: Cancel, the three remembered answers, then Allow.

`confirmations::Controller` composes a title panel, a scrolling detail
list and fixed action rows inside a fully visible rectangle: Cancel, the
alternate when the model has one, the further action when it has one,
the extra action when it has one, then Confirm. Details wrap at scalar
boundaries without loss; precomputed offsets into the captured strings
avoid borrowed self-references and allocation while handling ordinary
input or painting. Layout reserves at most 65,536 wrapped rows.
The `_in` constructors, optional action methods and `event_in` accept a
shared reservation policy for text capture, initial layout and resizing.
An empty detail string costs no text reservation.
Insufficient width, height, label space or wrapping capacity refuses
with `NoRoom`, without omitting an action or part of the request. A
valid layout shows the complete title and action labels, at least one
detail row, and every action. Title and actions stay visible while
details scroll, separated from the fixed controls by the detail list's
own bezel (`chrome::List`). Resize retains the selected detail and
scroll anchor by entry and byte offset, then reflows fallibly; a refusal
closes with `Unavailable` and never leaves an old invisible confirmation
target active.

Focus starts on Cancel. Tab/BackTab cycle only through the detail list,
Cancel, the alternate if any, the further action if any, the extra
action if any, and Confirm; without an alternate, `Focus::Alternate` is
never focused and has no row, and likewise `Focus::Further` without a
further action and `Focus::Extra` without an extra one. Up/Down,
PageUp/PageDown and Home/End navigate details; Activate acts only on the
focused action. Escape cancels. `Key::from_chord` is the default set:
Tab and Shift+Tab, Up and Down, Page Up/Down, Home and End, Return or
Space for Activate and Escape; Left and Right, like any chord it names
nothing for, reach the dialog as `Event::Other`. Primary pointer press
arms an action and release on that same action chooses it; moving away
or any intervening keyboard input, including repeats, cancels the arm.
Pointer actions preserve the keyboard focus choice; abandoning a pointer
gesture cannot move the default keyboard action to Confirm. Blank detail
rows do not select content. Outside input is consumed without closing or
reaching underlying controls. Other unhandled input is consumed. Key
repeat never activates. Focus loss cancels; resize cancels a pending
gesture and returns focus to Cancel. A missing or changed revision
closes stale without confirmation.

Confirmation, cancellation, stale data and an unavailable resized layout
each produce one `Closed` outcome. Later events are ignored and a closed
dialog emits no draws. The controller captures an optional opaque prior
focus ID, exposed by `prior_focus()`; the consumer supplies whether that
exact control still exists. Event handling returns an outcome directly;
resize failures are represented by `Closed` with `Unavailable`. A close
returns that ID only when valid, for the adapter to restore focus. The
adapter routes input through the modal controller while it is open and
executes only the typed outcome; td-ui grants no process authority. The
adapter must not position Confirm, nor an alternate such as Discard, a
further or an extra action, beneath the pointer that opened the dialog:
a second click in a double-click is otherwise a fresh gesture.

`confirmations::KEYS` is the dialog's keys as a key list shows them, so
each program with a dialog lists the same rows for it.
`tests/confirmations.rs` pins the default chords, the listed keys being
exactly the ones `Key::from_chord` takes, default cancellation, focus
confinement, press/release pairing, duplicate/repeated input, outside
input, stale data, focus loss, resize refusal and focus restoration. It
covers capture independence, lossless Unicode wrapping and scrolling,
the full one-MiB request bound, malformed input and unusable geometry. A
three-way dialog's rows stand in order inside it, each choosing its own
action by press and release and the alternate by Tab and Activate, each
painting its own label with only the focused row highlighted at scales
one through four; its label is bounded and validated, counted in
storage, and refused with `NoRoom` when too wide or when the height
holds only two actions, and a resize to such a height closes it
`Unavailable`. A four-way dialog's rows stand in that order, each
choosing its own action by press and release and the further action by
Tab and Activate, each painting its own label with only the focused row
highlighted at scales one through four; a further action without an
alternate takes the alternate's place, a three-way dialog never focuses
`Focus::Further`, and the further label is bounded, validated, counted
in storage and refused with `NoRoom` when too wide or when the height
holds only three actions, and a resize to such a height closes it
`Unavailable`. A five-way dialog's rows stand in that order, each
choosing its own action by press and release and the extra action by Tab
and Activate, each painting its own label with only the focused row
highlighted at scales one through four; an extra action alone takes the
alternate's place, a four-way dialog never focuses `Focus::Extra`, and
the extra label is bounded, validated, counted in storage and refused
with `NoRoom` when too wide or when the height holds only four actions,
and a resize to such a height closes it `Unavailable`. Draw-stream and
pixel checks at scales one through four keep the controls within the
dialog, preserve pixels outside it and respect partial damage.

## Shared directory finder

`finder::Listing` is one folder as the consumer read it: its path as
shown, its `Entry` values in the consumer's order, and whether the read
stopped short. An entry is a name, a right-aligned meta, a `Kind` of
folder or file, whether it can be descended into or chosen, and whether
it carries the mark, the list's star prefix: set on the entry with
`with_marked` or on the shown listing by entry index with `set_marked`,
refused `NoEntry` for one not there; what a mark means, a multiple
selection in td-portal, is the consumer's, and the marks go with the
listing they were on. The consumer reads the filesystem under its own
bounds and trust, as td-portal's chooser, td-editor's directory tabs
and td-review's repository chooser do, and the widget reads nothing: at
most 4096 entries, 1024-byte names, 16-byte metas, a 4096-byte path and
one MiB of name and meta text between the entries, all control-free,
refused before capture. `storage_bytes` on the listing and the
controller exposes the retained capacities for consumer accounting.
The `new_in` constructors admit text copies, note space and shown indices
through one caller policy. The consumer supplies the entry vector.
`set_listing_in` reserves before changing the listing, so a refusal keeps
the previous folder, query, note and selection.

`finder::Controller` lays a path row, a filter `TextEntry`, the entries as
a `List` and a status row inside one rectangle: four `ROW`s and twenty
cells at least, the list taking the whole rows between, else `NoRoom`. It
owns the filter query, the shown indices, the selection and the scroll
window; construction, like `set_listing`, selects the entry it is given
by name when listed, else the first. The filter is the launcher's rule,
`filter` mounted from the compositor: `insert` takes ASCII folded to lower
case under `MAX_QUERY_BYTES`, and every whitespace-separated term is found
in the name, `matches`' rule with the name folded at the comparison so no
folded copy of each name is held; a change resets the selection to the
first shown.
Up/Down, PageUp/PageDown and Home/End move and reveal the selection and
honour repeats; a move that goes nowhere is consumed. Activate descends
into an enabled folder (`Descend` with the entry's index) and, when files
are what is chosen, chooses an enabled file; Accept chooses the listed
folder itself (`Here`) when folders are chosen, so a selection resting on
a subfolder cannot be taken for the folder in view, and the selected
enabled file otherwise; Parent, and Backspace on an empty filter, ascend
(`Ascend`); Escape cancels. A repeated Activate, Accept, Parent, Escape or
empty-filter Backspace is consumed. A press on a shown row selects it
and the wheel over the list moves the window, keeping the selection in
it; a press in the list's scrollbar gutter holds the bar as the message
list's does, its motions moving the window the same way wherever the
pointer goes, until the release, the next press, an event the finder
does not read, a new listing or filter or the close; other pointer input
on the finder is consumed, and pointer input off its rectangle is
ignored, the consumer's to act on (its bar, its own controls). Descend
and Ascend leave the widget as it is: the consumer lists the folder and
installs it with `set_listing`, which clears the filter and the note and
selects the entry it names (the folder an ascent came from), or says why
it could not with `set_note`, shown in the status row until the next
listing. Resize relays out and keeps the selection shown; a layout that
cannot hold the finder closes it
`Unavailable`. A choice, a cancel and an unavailable layout each produce
one `Closed` outcome; later events are ignored and a closed finder emits
no draws. The consumer owns physical key bindings, the double click it
turns into Activate, the prompt that tells the user what Return, Backspace
and Accept do (the finder paints no affordance for them), and whatever the
chosen path is used for; the widget grants no process authority.

`emit` paints chrome under the rectangle, the path's tail when it is
longer than the row, the field with its `Filter` placeholder, the list
with a folder's meta `folder` when the consumer gave none (a meta is left
out of a row that cannot keep `LABEL_COLUMNS` of the label beside it, so
a meta at its bound never hides the name), `No match` or `Empty folder`
in an empty list, and the status row under a rule: the entry count
(`0 entries` for an empty one), the match count over the total while
filtering, `cut short` for a truncated read whether or not anything was
listed, or the note. Painting allocates nothing. The source check in
`td-widgets/tests/confinement.rs` bans formatting, collecting and boxing
in the module.

`tests/finder.rs` pins the listing bounds (the text bound measured as
text, not capacity), the filter rule, navigation and reveal, an empty
listing taking every key and press, the outcomes of choosing in either
mode and of a disabled entry, listing replacement selecting by name, the
note's life, the press and wheel paths on and off the finder, the
scrollbar's drag, jump and release, a meta left
out of a row too narrow for it, a long query keeping its caret in a
narrow field, the geometry refusals and resize, and draw-stream and pixel
oracles at scales one through four keeping every draw inside the
rectangle, naming each band's text with counts of several digits and
leaving the surface around it untouched.

## Shared time-series charts

`charts::Chart` is a borrowed, validated view over caller-owned `Time`
and `Series` slices. `State` owns only an optional semantic selection and
an armed pointer gesture, so a consumer needs no self-reference or copied
history. Construction, ordinary input and painting allocate no storage
and perform no I/O. The caller owns collection, units, aggregation,
series choice, downsampling and revision policy.

A view admits up to 1024 strictly increasing u64 timestamps and 16
nonempty, uniquely identified series. Each series has one optional u64
value per timestamp. Zero samples are allowed. Labels are nonempty,
control-free and at most 128 bytes. The caller supplies a nonzero maximum,
its display label and units, plus a nonzero display divisor and zero
through six decimal places. Displayed values round half up in a fixed
stack buffer, so percentages and byte units retain integer observations
without unreadable raw counters. Values above the maximum and overflowing or
above-maximum stacked sums are refused. Invalid data never becomes a
partial plot. The view must fit completely inside a valid surface and
show its labels, legend and a plot at least two label rows high; otherwise
`NoRoom`
allows the consumer to show its fallback.

Lines interpolate only between adjacent present observations. A stacked
column requires every component; a missing value makes a gap in that
column rather than an invented zero. Cumulative boundaries interpolate
with exact integer arithmetic and consistent rounding, keeping layer
order and the maximum intact even at u64 limits. Painting and hit testing
share these clipped columns. Fixed input bounds and `MAX_AXIS` bound
emission to at most 155648 draw commands (`DRAW_LIMIT`); input validation
and the maximum-size draw oracle pin the work bound.

Explicit observation markers preserve isolated readings whose timestamps
fall between pixel columns. Markers paint after the interpolated plot;
later timestamps and then later series paint last where their markers
overlap. Hits use the reverse order and return the visible marker's exact
timestamp and opaque series ID. Elsewhere a hit returns the nearest
supplied timestamp (earlier on a tie), with a series only inside a stacked
band or within three scaled pixels of a line. A zero-height band has no
hit. The widget never interprets an ID as a PID or invents an identity
for a gap. The consumer may use a typed Other series to open a ranked list.

Axes, units, all legend labels, selected time and the selected series'
value are textual. A single observation has one centered timestamp label.
Missing selections or values show Unavailable. With no observations,
legends remain informational and emit no selection because there is no
timestamp to select. A selected time has a contrasting outlined plot
marker; the selected legend and graph focus use contrasting text and
backgrounds. A time absent from the supplied observations has no marker.
Legend clicks select that series at the current valid time, or the newest
time when none is retained.
Previous/Next/First/Last time keys and Previous/Next/Clear series keys
provide pointer equivalents. The adapter routes keys only while the
graph has focus and supplies focus separately for painting.

A primary press captures the semantic target and caller revision;
matching release selects once. A different revision, layout or plot mode
disarms even if a resize event was omitted; stale motion/release returns
Stale. A fresh press or key still processes its own intent. Moving away,
focus loss, resize, other input and keys (including repeats) cancel the
arm. Previous/Next time keys honor repeats; other repeats are consumed.
A consumer
may set a selection explicitly; unavailable IDs/times are not silently
retargeted until a new navigation intent. An explicit Resize event also
disarms when the geometry is unchanged. Navigation from an absent time
starts at the newest observation before applying the requested step.
Idle motion and cancellation events return Ignored when no arm exists.
`cancel_gesture()` retires input without a view, including before a
relayout that may refuse with NoRoom; it preserves the selected time/ID.

`tests/charts.rs` covers line/stack paint-hit agreement, gaps, isolated and
coincident readings, timestamp and counter extremes, keyboard and pointer
selection, refresh and interrupted gestures, input maxima/refusals and
bounded drawing. Scale 1-4 pixel oracles preserve pixels outside the
chart and compare partial repaint with full repaint.

## Shared split pane

`split::Controller` partitions a fully visible rectangle horizontally or
vertically into two children and an eight-pixel logical divider. Config
supplies nonzero logical child minima, each bounded by `MAX_AXIS`;
Surface scale converts them once into device pixels. `Share` stores an
exact nonzero-denominator fraction for the preferred first-child extent.
Layout clamps to both minima without changing that preference, so a
temporary small window cannot permanently move the divider. A stationary
click/release leaves that exact preference intact, including while
clamped. A drag released back at its initial position restores the
captured preference too.

A valid `Layout` contains three disjoint rectangles covering the entire
input rectangle. If the extent cannot hold both minima and the divider,
`layout()` returns None, emits no draws and supplies no hit targets. An
empty rectangle contained in the surface uses this same fallback. The
consumer owns the fallback and retains its content state. Invalid
surface or out-of-surface resize returns an error after retiring old
geometry and pointer capture. No child receives overlapping or invisible
hit regions. Focus gained during fallback is retained when useful
geometry returns.

A primary press on the divider takes local pointer capture, preserving
the offset within the handle. Motion and release adjust the split even
outside the window, clamping safely. A focused divider accepts decrease,
increase, first-minimum and last-maximum keys; the consumer maps
physical keys for the chosen axis. Keys, resize and focus loss end a
drag. A release without capture does nothing. A new press outside the
divider retires old capture and returns Ignored so a child can handle
that press. Repeated focus assignment is consumed without claiming a
visual change. The preferred share is exposed for the application; the
widget neither persists it nor owns child content.

Painting emits only the divider and its grip, with a distinct focused
background, through the clipped semantic draw stream. Geometry, input
and painting allocate no storage and use no I/O. Twelve tests cover both
axes and scales 1-4, exact partition/minima, extreme pointer
coordinates, keyboard movement, capture cancellation, temporary
clamp/fallback restoration, stationary/returning clicks, invalid inputs
and focused/partial repaint pixel oracles on both axes that leave child
pixels untouched.

## Completed double clicks

`pointer::DoubleClick<I>`, reexported from the no_std `td_draw::pointer`
module, pairs completed semantic clicks on the same opaque
identity within 500 milliseconds and four logical pixels per axis. The
caller supplies monotonic nanoseconds and logical coordinates; the helper
reads no clock and allocates nothing. Backward time, excessive delay,
distance or a different identity starts a new candidate. A completed pair
is consumed, so a third click cannot reuse it. The caller cancels on other
input or geometry/focus changes and remains responsible for matching each
individual press/release against its captured target. Tests cover identity,
time, coordinate extremes, explicit cancellation and consumed pairs.

## Following links

A Control-press on a link opens it in the browser in td-editor's
documents, in td-mail's messages and in td-news's articles,
which each shows in the editor's pane (td-news's log cuts its lines at
the pane's width, so it follows none), and in td-term's grid. The rule
lives in the no_std `td_draw::links` module. The toolkit reexports it
as `links` and owns the launch so all programs agree.
`links::at` finds the link over the byte under the pointer: an
`http://` or `https://` scheme with at least one byte after it, running
to the next ASCII whitespace or `<>])"'` backtick, trailing `.,;:!?`
left out, which is td-mail's link-list rule. It looks at most
`MAX_BYTES` either side of the byte, and a run longer than that on
either side is no link, so a press costs the same in any line. td-term
reads its grid's row through it (td-term/DESIGN.md §3).
td-editor's controller maps a surface pixel to the glyph under it
(`Controller::link_at`, read-only) and the program follows what it
answers: a press over a link opens it and is not the document's press,
so the caret, the selection and a drag are untouched; a press anywhere
else is a plain press. A followed press also ends a click sequence, so
the next press is a first click.

While Control is held with the pointer over the window, the link a
Control-press there would follow is underlined, so a person sees what
will open before pressing. The widget window reports the pointer as
`Input::Hover` and td-editor's native window reads its own; each program
hands the controller the point (`Controller::hover_link`) only where a
press would reach the pane and follow (no menu, finder or prompt taking
the press, the mouse on in td-mail's and td-news's configuration, and in
td-news an article), and none otherwise. The controller
keeps the point, not the link, and its scene underlines the link
`link_at` finds there in the text it draws, a one-pixel-per-scale rule
along the cells' last row in the glyphs' ink, so text that changes or
scrolls under a still pointer is underlined as it now is. The point
moves no caret, selection or controller generation; `hover_link`
answers whether the link under the new point differs from the one under
the old, both in the text as it is now, and only then does the program
redraw (a change of the text is its own redraw). It keeps the link it
found with the generation, tab and revision it found it at, so each
point the pointer moves to walks the layout once, as a drag's motion
does, and a scene of the same state walks it for none. The underline
also shows while the button is held, where no press can begin until
the release; hiding it there would flicker it off and on under every
Control-click. td-term does not underline yet.

`open::link` refuses anything that is not one link whole
(`links::whole`, the same rule without the press's bound, so a link
found at any byte opens), so no option, whitespace or other scheme
reaches the browser's arguments. `open::url` takes a URL a program lists
from markup or a feed rather than finds in shown text (td-news's links
and an article's own link), whose ends the markup gives, so a `)`, a
quote or a trailing `.` the text rule leaves out is kept: it must be an
`http://` or `https://` scheme, in any case, with at least one byte
after it, that not a further `/`, and hold no whitespace, control
character or backslash, so it too is one word and no option, and the
host a browser opens is the one its text names: a browser reads `\` as
`/` and skips slashes after the scheme, so
`https://evil.example\x.example/` and `https:///evil.example/` would
open `evil.example`. td-term's
OSC 8 links pass the same test (`open::is_url`) before they are ruled,
shown or followed. `open::file` is the one other target: a local file
the program wrote (td-news's digest), which must be an absolute UTF-8
path and is given as a `file://` URL with every byte but an unreserved
one or `/` percent-encoded. The no_std `td_widgets::open` module validates
listed URLs and builds file URLs from Unix path bytes, reserving the
complete encoded size before writing. The portal's `OpenURI` refuses `file`
(`applications/updates.md#opening-links-and-attachments`), so a program
in a jail cannot open one this way. The browser is the program's
configured command, else `BROWSER`, else `xdg-open`, split on whitespace
and run directly, never through a shell: a word holding `{url}` has it
replaced by the link (quotes put around the bare placeholder are taken
off), and a command without one gets the link as its last word. The no_std `Browser` borrows those words, reserving one
scratch buffer for the largest compound argument before emitting any.
The toolkit feeds each argument directly to the process builder. A spawn
error names the program and reports an OS code or error kind.
The child's standard streams are `/dev/null`, its environment is the
program's without `WAYLAND_SOCKET` (so the browser cannot speak on the
program's display connection) and, through `open::link_on`, with
`WAYLAND_DISPLAY` set to a path the caller names (td-term, whose own
environment need not name the socket it dials, names that socket, made
absolute so the browser's libwayland does not resolve it under
`XDG_RUNTIME_DIR`), and it is reaped on its own thread, so the window's
loop never waits on it; the program reports the program started, or why
none was, in its status. A `WAYLAND_SOCKET` descriptor the program
inherited without close-on-exec is still inherited by the browser, as by
any child: the client duplicates it and leaves the original alone. td's
launchers pass `WAYLAND_DISPLAY`. The pins in `tests/confinement.rs`
hold `BROWSER` as the opener's one environment read outside tests (the
face and theme files' reads are pinned with them), the `WAYLAND_SOCKET`
removal and the named `WAYLAND_DISPLAY`.

`viewer` opens PDFs for td-mail and td-web on a host (td-pdf/DESIGN.md
§8.5). The no_std `td_widgets::viewer` checks document bytes and type,
the viewer entry's supplied metadata and the child exit code. The host
looks up the entry without following links and runs the viewer.
A document is a PDF by its declared type (`application/pdf`,
its type and subtype compared without case and its parameters ignored,
or `application/octet-stream` with a name ending `.pdf`) and `%PDF-`
in its first `HEAD` (1024) bytes together: a signature alone, in an
HTML page or a text file, never makes one. td-pdf-view is found beside
the program's own file (`std::env::current_exe`), where
`./install-apps` puts both
(`applications/host-mode.md#an-unjailed-installed-launch`), so a launch
by name or by path, or a program run with no launch, finds the build it
came with, and no variable a shell left behind names another. It must be
a regular file, not a link (its own entry, so a link planted there
cannot name another file), its owner may run, owned by the program
file's owner and writable by no one else, so no other user who can make
files in that directory (a shared or sticky one) can plant one. A
program whose own file was replaced while it ran (`./install-apps`
again) finds none: the new viewer is not the build it came with. A
program on a `WAYLAND_SOCKET` descriptor is on its own connection, which
the viewer cannot share, and a `WAYLAND_DISPLAY` left beside it may name
no socket or another compositor's: it opens documents as it did before.
Any other reaches the display as td-ui does, by `WAYLAND_DISPLAY` or its
default. The viewer is started with no shell, its output on `/dev/null`,
without the program's `WAYLAND_SOCKET`; `open_file` reaps it on a thread
of its own and, should it end with `REFUSED` (2), td-pdf-view's status
for a document it refuses before any window (encrypted, not opening, or
too large), runs the program's fallback there, which opens the file as
before; a viewer that ends otherwise, after its window, has shown the
document and hands nothing back. `open_stdin` hands the child to the
caller, which writes the document and reaps it. The confinement test
holds `viewer.rs` to two environment reads (the descriptor and the
program's file), the removal, and no shell.

## Shared tree table

`tree_table::Model` captures a validated visible preorder over opaque
`Copy + Ord` row IDs. The consumer chooses the full hierarchy, filtering,
expansion and sibling ordering; each visible nonroot names its nearest
preceding ancestor, whose children must be expanded. Root rows have no
parent and depth zero. Duplicate IDs, depth jumps, revived old ancestors
and children beneath collapsed or leaf rows are refused. Synthetic roots
have ordinary opaque IDs; the widget gives them no process authority.

The model owns only row metadata, a sorted ID/index lookup and column
headings. `Model::new_in` admits the index, rows, headings and each title
through the caller's reservation policy. It sorts without allocation and exports
capacity-based `storage_bytes()` including titles and inline model state,
not allocator bookkeeping. Limits are 32769 visible rows, accommodating
32768 processes plus a synthetic root, depth 256, 16 columns, 128-byte
nonempty control-free headings and 16 MiB of model
storage. Columns provide logical minimum/preferred widths, at most 8192;
minima hold their complete headings, insets, sort mark and border. The first minimum is at
least 32 pixels; consumers can widen it to reveal deeper indentation.

Cell values remain in the consumer. `Cell::new` validates control-free
text through 4096 bytes, with an explicit empty-cell fallback.
`Cell::with_lead` draws the cell's first scalar, a mark such as a state
before its text, as a `Lead` says, and the rest a cell on in the row's
ink: `Quiet` in `LINE_NUMBER`, `Accent` in `ACCENT`, `Warning` in
`WARNING` and `Alert` in `MISSPELLED` on an unselected row, where the
mark takes the row's ink on a selected one, focused or not; `Badge` in
`PAPER` on an `ACCENT` box its glyph cell, inverted (`SELECTED` on a
`PAPER` box) on a focused selection, where the accent would all but
vanish, and drawn exactly when its glyph is, clipped with it. Each
pair is one the theme floors already hold: line numbers and the status
inks on paper, paper on the accent and the selection. `emit`
requests borrowed values only for rows and columns intersecting both the
visible viewport and damage, then streams clipped draws without allocation
or I/O. Returned text must outlive the complete emit call; a callback cannot
return a borrow into its mutable formatting scratch. Consumers prepare
numeric strings in a bounded visible cache before painting.
Numeric columns align right; the first column reserves 16 logical pixels
per hierarchy level and a disclosure slot, clipped to that column. A row
with children shows its disclosure as a box nine logical pixels square in
the row's ink, holding a minus, and a plus while collapsed; it is drawn
as fills rather than a glyph, none overlapping another, so it is the same
crisp mark at every scale in either face.

`Controller` owns the model and stable selection. A model replacement
preserves selection and the first visible anchor by ID when present
(subject to viewport clamping), clamps the old position when its anchor disappears, and clears selection
when its ID disappears. Replacement preserves widths when headings and numeric roles are unchanged,
clamping to new minima; a changed column schema uses its new preferences.
`width` and `set_width` let the consumer save and restore widths. Mutation,
resize, focus changes, scroll and keys retire pending pointer capture.
`captured()` lets a consumer defer refresh while a pointer gesture is active.
The consumer must replace the model when row membership, ordering or
expansion changes; editing values alone does not reinterpret row IDs.

Shared geometry moves headings and cells together during horizontal
scrolling. A vertical scrollbar has a reserved gutter; a horizontal one
appears only when columns exceed the viewport. Captured scrollbar motion
retains its grab offset and exact starting position, clamps beyond the
window and ends on release or cancellation. Wheel-style scroll events
carry rows and 16-logical-pixel horizontal steps. Invalid geometry returns
an error after retiring old draws and hits. Extents too small for a header
and one row yield no layout, leaving the consumer its fallback.

Pointer presses capture row IDs and a role: selection, disclosure or
column heading. Matching release emits that semantic intent once. Moving
away, refresh, focus loss and resize prevent a later release from naming
a new row at the old position. Moving away retains canceled capture until
release, consuming that release without an intent even outside the table.
Disclosure intents include the requested
expanded state; sort intents name a column, without applying policy.
Pointer presses give rows keyboard focus; clicking a sort heading keeps
that row focus. Reapplying the same focus preserves capture, while changing
focus retires it. Selected rows and keyboard-focused headings have
contrasting feedback.
The consumer provides an optional ascending/descending sort indicator.

The adapter routes focus to rows or a validated heading. Up/Down,
PageUp/PageDown and First/Last select and reveal rows. Up/Down without a
selection start at the first visible row; unchanged navigation is
consumed without repeating a selection intent. Left collapses an
expanded branch, otherwise selects its parent; Right expands a collapsed
branch, otherwise selects its first visible child. Activate emits a row
activation or heading sort intent. Header Left/Right and First/Last move
and reveal the focused heading. ScrollLeft/ScrollRight move the
horizontal viewport. Navigation honors repeats; repeated Activate is
consumed. The consumer owns physical key bindings and focus traversal;
`Key::from_chord` is the default set: arrows, Page Up/Down, Home and End
for First and Last, Shift+Left/Right to scroll sideways, and Return or
Space to activate.

Tests cover the default chords, bounded hierarchy and text validation,
stable ID/anchor replacement, stale and interrupted gestures, disclosure
and navigation, scrollbar capture, horizontal header/cell/hit alignment,
visible-only formatting, fallback and scale 1-4 clipping/partial-repaint
pixel oracles, and the disclosure box's exact plus and minus, its colour
on a focused selection, its clipping to partial damage and its absence
on a leaf, at scales 1-4.

## Shared message list

The no_std `td-widgets::messages` module owns layout, painting, input and
copy. Its caller supplies the caches for text measurements and fitted
pictures. The toolkit keeps both behind mutexes so messages and lists
remain shareable. It recovers measurements after poisoning and skips a
picture if its cache lock is poisoned.

`messages::Controller` is a chat transcript over one rectangle, built
for td-agent's conversations (`td-agent/DESIGN.md` §4) and general to
any program that shows one. It owns its messages and their layout. A
`Message` is a header label (its role or source: user, a peer,
assistant, a tool's name), an optional status shown after the label and
an optional verdict shown before the copy button, each in a `Tone`'s ink
(a verdict with its mark, a tick, a cross or a dot), and up to
`MAX_SECTIONS` sections of caller-supplied text in order. A message
may also carry one action button of its owner's (`Message::action`, or
`set_action` on one shown), captioned in at most `MAX_ACTION_CHARS`
characters of a label: the list draws it and reports its press, and the
owner decides what it does (td-agent's Debug). A section is
untitled body text, or titled (reasoning, a tool's arguments), which
collapses to its title row; an excerpt section shows at most
`EXCERPT_ROWS` rows and `MORE` below them when it has more. A message
may carry a `source`, the text its copy action copies in place of its
sections: a tool block is a message whose sections are its arguments
and the excerpt of its result, and whose source is the whole result the
caller retains. Labels, statuses, verdicts and titles are nonempty,
control-free and at most `MAX_LABEL_BYTES`; a section's text and a
source are at most `MAX_TEXT_BYTES` (the clipboard's ceiling) of any
text, a tab drawn as a space and another control scalar as the
replacement character; at most `MAX_MESSAGES` messages and
`MAX_TOTAL_BYTES` of text between them, and at most `MAX_LINES` laid-out
rows. `push` appends, `append` adds text to a section as a reply streams
in, `replace`, `set_status`, `set_verdict`, `set_action` and
`set_source` change one,
`set_collapsed` and `set_section_collapsed` fold one; each allocates
fallibly and leaves the list as it was when refused. `remove_first`
trims the oldest and is never refused: a trim cannot grow a layout, and
a list left without one lays out again if what remains fits. A list
given messages or text, or unfolded, while it had no layout (below),
since nothing counts rows then, may lay out past
`MAX_LINES` at its next width, which `resize` refuses with `Limit`
until a trim makes room.

The layout is rows in the cell model: a `ROW`-tall header, title, text
and more rows a cell high, and a `GAP` below each message, all scaled;
a styled section's rows are as tall as the prose line of the largest
size on them while the list has prose faces (Styled sections, below), a
cell without them.
The rectangle less a `chrome::List`-sized scrollbar gutter holds the
rows, text a cell in from each side. Text wraps at the columns that
leave: a newline ends a row, a row breaks after the last space or tab
that keeps its word whole, else within the word, and a space or tab
reaching past the last column stays on its row unshown, so the rows tile
the text between newlines; a newline right after it, or the text's end,
adds no empty row. Appended text is wrapped from its section's last
shown row on, since a row starts with nothing carried from the one
before, so a reply streamed in small pieces is laid out as it arrives
rather than rewrapped whole, and lays out as the whole text would. A
header shows its open or shut mark, the
label, the status two cells after it, the verdict a cell before the
buttons: a `chrome::Button` reading `COPY_LABEL` at the right, inset by
`BUTTON_MARGIN`, and a message's action button, as wide as its caption
and a cell either side, a cell before it, when the header has room for
it past the fold mark's three cells (a narrower header neither draws it
nor takes its press, so the mark still folds); the label and status
stop a cell short of the verdict, so at the narrowest layouts the
buttons may leave the label no room.
A full message's header is `CHROME` under a `BORDER` rule, the focused
message's `SELECTED_ROW`; text is `INK` on `PAPER`, selected text the text entry's
`SELECTED` with paper ink while the list has focus and
`INACTIVE_SELECTION` without; titles and the more row are
`LINE_NUMBER`. A rectangle narrower than `MIN_COLUMNS` and the gutter,
or shorter than a `ROW`, lays nothing out: `has_layout` is false, the
list draws nothing and ignores input, the consumer shows its fallback,
and a resize that gives it room lays it out again at the place it
showed; one outside the surface is refused.

The view scrolls by row: `Up` and `Down` a row, `PageUp` and `PageDown`
to the first row the view did not hold whole and back, `Home` and `End`
the ends, the wheel a row per row of travel, a drag past the view's top
or foot a row per motion, and the scrollbar: a press in the gutter holds
it until the release or a cancel, on the thumb grabbed where pressed,
elsewhere its middle jumping to the press, and each motion shows from
the row the thumb's place falls in (`Scrollbar::position_at` in font
pixels, as the editor's and the tree table's drags use it, from the bar
as the list stands at each motion, so rows that came meanwhile are
reached), the bar's end being the last page, which the list then follows
again; a resize, a lost layout or a focus loss lets it go; a bar with
nothing to scroll takes the press and does nothing. The last page is the
earliest row from which the rest fit, but never past the last message's
last header, title, text or more row, so a view too short for a header
and its gap shows the header. At the end the list follows: a message
arriving or text streaming in keeps the end shown; scrolled back, the
first shown row keeps its place in the text through every change, resize
and period without a layout (the row holding its start, or the title of
a section folded over it). A fold the user asks for (a press or `Toggle`) keeps
the first shown row rather than the end, so the row pressed stays where
it was; the list follows again only if that leaves the view at the end.
`PreviousMessage` and `NextMessage` focus a message, the first shown
when none is, and scroll its header into view, as `Toggle` does.

A selection is two `Point`s, a byte of a section of a message, so it
spans messages in reading order. A press on text starts it, Shift
extending the selection's head from its kept anchor, and the drag moves
the head; a second press within `MULTI_CLICK_MS` of a click's release
and four scaled pixels of it selects the word of letters and digits
under it, across rows it wrapped over but not into text the section
hides, and nothing past a row's text; its drag does not extend it.
The pointer over chrome is the nearest point: a header its message's
start, a title its section's, the more row its excerpt's shown end, the
gap past the message's sections, above the view the first shown row's
start and below the rows the last's end. Copying visits shown text
only. A section's shown text is the source from its first shown row's
start to its last's end, newlines and empty rows included; the
selection's part of it is one piece, a section the selection only
touches at an end gives none, an empty section strictly inside it an
empty piece, and a blank line goes between two pieces. So a selection
within a section copies exactly the source between its ends, newlines
at either end included, a select-all copies what the whole-message copy
would of a message with no `source`, nothing hidden and neither its
first nor its last section empty, and no header, title, status,
verdict, button or more row is ever copied; a collapsed section's and
an excerpt's hidden text are not selected. A press on a header focuses its
message and starts no selection; on its first three cells it folds the
message, on the copy button it copies the message whole, and on an
action button it copies nothing and `Outcome` is `Action` with the
message's index, at the press as a copy is. The list has no key for
an action: its owner binds one if it wants, on `focused_message`, as
td-agent does. An owner moves the focus itself with `focus_on`, which
reveals the message's header as `NextMessage` does; td-agent's keys to
the person's own messages use it. A press on a title row folds the
section.

Where the face draws icons, the owner says so with `set_icons`, and the
header's buttons are then icons: the copy button `COPY_ICON` (two
squares, Nerd Fonts' `fa-copy`), and an action given one with
`set_action_icon` its own, each `ICON_CELLS` wide, flat on the header's
ground with its icon half a cell in, at the places and a cell apart as
the captions were and pressed as they are; an action with no icon keeps
its caption, and taking an action off (`set_action` with `None`) takes
its icon too. The bitmap face has no icons, so an owner without the
pinned face leaves them off. The owner tells the list where the pointer
hovers with no button held (`hover`, from the window's
`Handler::motion`), which answers whether the button under it changed;
only a point inside the view counts, so a header cut off at the view's
foot has no button below it. An icon button under it is lit `BORDER`,
which stands off every ground a header has (`CHROME`, `PAPER`, `BUBBLE`
and a focused one's `SELECTED_ROW`); a captioned button is not lit. `tip` names the button
under it, icon or caption: its message, its `Target`, its
rectangle and its tooltip's text, `COPY_TIP` (naming the list's own
`CopyMessage` chord), the action's tip, or its caption without one;
over a styled section's link it names the link (`Target::Link`), the
span its glyphs take on that row and its target, so where a link leads
shows before it
is followed. The
list draws no tooltip and keeps no clock: the owner places a
`chrome::Tooltip` on `tip`'s rectangle after its own delay. An action
icon is a non-control scalar and its tip a label, counted in the list's
bytes.

A message sits on a `Side`: `Full`, across the list as above, the
default; `Plain` or `Divider`, across the list as `Full` is but on the
paper; or as a bubble, `Left` for the others' messages and `Right` for
the person's own. A plain message is a reply that reads as the page's
own text: its header has no band and no rule, its ground `PAPER`, its
fold mark and label in `LINE_NUMBER` ink, so the text below leads, and
its text is `INK` on `PAPER`. A divider is a notice between the others:
its header is a plain one's with a `BORDER` rule a scale pixel high
across the header's middle, from a cell past what the header shows (its
label, status and time) to its label's limit, a cell before its
verdict, and none where the header shows up to that limit; its text,
plain or styled, is a plain message's, since a notice may report a
failure. A focused plain or divider header is the selected row's, as a
full one is, and a focused divider draws no rule over it. A bubble's text wraps short of its far side by a fifth
of the list's text columns, its room, and it is as wide as its widest
laid row, a title row's mark and title and the more row included, kept
as the message is laid out and widened as text streams in, or as its
header needs for its label, status, verdict and buttons spaced as a full
header spaces them, up to the whole view, so a long status is not cut; a
cell each side, `MARGIN` (eight pixels, scaled) in from its side of the
view, or as far as the view holds beside a bubble that wide; a bubble
wrapped to its room keeps the room less that margin beside it for its
time. Its rows are drawn, hit
and read back (`shown`) within it: its text a cell in from its own edge,
a press and a double click at their columns there, its buttons and fold
mark at its own right and left; a press beside it on its header or a
title row focuses it and folds nothing. A bubble has no rule: it is its
side's ground, `CHROME` for the others' and the palette's `BUBBLE` for
the person's own, its header the selected row's when focused, and its
foot too when the header is its only row, its title and more rows in
line-number ink on that ground; its top corners are stepped round on its
header and its bottom ones on a foot of `CORNER` pixels (eight, scaled)
taken from the `GAP` (sixteen) below it, a pixel row a fill. A message may carry a time
(`Message::time`, `set_time` on one shown), at most `MAX_TIME_CHARS` of
a label and a tip, counted in the list's bytes: beside a bubble's
header, a cell from it on its far side, when the view on that side of
the bubble holds it and a cell each side; in a header across the list
after its label and status, when it ends before the verdict; in
line-number ink. The pointer on it names
it to `tip` as a `Target::Time` with its tip, beside `Target::Copy` and
`Target::Action`. The list keeps no clock: its owner formats the time.

Copies go through the window's `Clipboard` (see "Widget window") while
the event is delivered, the button's at its press and the keys' at
theirs, since a release, a repeat or a poll has no serial: `Copy`
(`C-c`) copies the selection, `CopyMessage` (`C-S-c`) the focused
message, and the button its own. A message's copy is its `source` when
it has one, else every section's text whole, collapsed and excerpted
ones included, a blank line between two. `Outcome` says `Copied`, the
clipboard's `Refused`, or `NothingToCopy`; a copy past the clipboard's
ceiling is refused as `TooLong` before the text is gathered. A repeat
never copies or folds; navigation honours repeats. `select_all`,
`clear_selection`, `selected_text` and `message_text` give a consumer
the same without a key.

The caller owns the clock, passed with each press and release in
milliseconds, the key bindings (`Key::from_chord` is the default set:
`Up`, `Down`, `PageUp` and `PageDown`; `Home` and `End`, and `C-Home`
and `C-End`; `M-Up` and `M-Down`; `Return` to fold; `C-c`, `C-S-c` and
`C-a`), routing the wheel and keys to the list when it has focus, focus
itself (`Event::Focus`), and what a message means. Painting and input
allocate nothing, but for the text a copy hands the clipboard and the
rows a fold lays out, which it reserves fallibly as its setter does,
and the prose measures' bounded cache under its own budget, which the
layout fills with the advances a paint or hit test asks, so these
measure again (parsing a face) only after the cache has started over
at its bound; nothing
reads a clock, a file or the environment. `shown`,
`copy_button` and `action_button` give a consumer the shown rows and a
header's buttons for its driven read-back and its tests.

### Styled sections

The toolkit re-exports the styled text model from `td-widgets`. Its
byte limit matches the clipboard limit at compile time. The message
list borrows blocks, prefixes, style changes and source ranges from the
model. The `_in` variants of `new`, `block`, `text`, `put`, `line` and
`link` accept the caller’s reservation policy. The convenience methods
allow unlimited attempts. Refusal preserves content and retains any
capacity already reserved.

A section may show styled text (`Message::rich`, or `set_rich` on one
shown): a `rich::Rich` its owner builds from a source, td-agent's from
a reply's Markdown and the person's text as typed, its code styled
(`td-agent/DESIGN.md` §4). The list parses nothing.
The owner says what each piece is: `text`, a range of the source shown
as written, or `put`, text the source does not hold as such (a soft
break's space, an entity's character, an image's stand-in), standing
for a range of the source whole. Each piece has a `Look`: bold and
italic through the glyph's font style, struck through, code on a ground
of its own, monospace without it (`MONO`, for text aligned by its
columns, such as a table as written), quiet ink, or larger in prose
faces (`LARGE` a quarter, `LARGER` a half again the prose size, for
headings; the larger when both), and it may be in a link, whose target
`link`
records. Blocks give rows their shape: each starts on a row of its own
behind a prefix, a first row's and its later rows' of as many
characters (a bullet and spaces, a quote's bar on both), the block
wrapped to the room the prefix leaves; a code block stands on the
code ground; `gap` is a block with no prefix, an empty row unless text
follows it; `line` ends a row inside a block, standing for a hard
break's source. A piece holds no line ending, a prefix no control
character. Each piece is checked, and its room reserved, before
anything changes, so a refused piece leaves the text as it was; the
owner may keep building or give up. A `Rich` holds at most
`rich::MAX_BYTES` of shown text, of source and of prefixes,
`MAX_LINK_BYTES` of targets and `MAX_RECORDS` records (stretches,
looks, blocks and links together), and the list counts all of it,
records by the room they take, against its budgets.

The rows lay out over the shown text, so selection, words and the
`Shown` read-back work as on plain text, a row's text starting past
its prefix; the read-back holds a row's text, not its prefix. A prefix
takes at most half a row's columns, cut to them when it is wider, so a
deep nesting in a narrow bubble keeps its text half the row; the indent
is the row's own, so painting and every hit test use what wrapping did.

`Controller::set_prose` gives the list `prose::Faces`, or takes them
away, and lays it out again; it keeps a `prose::Metrics` of its own at
the surface's scale, measured again when a resize changes the scale,
since it paints through `Composition` and never sees the raster's.
Each styled scalar is measured in the glyph style it is drawn in: bold
and italic as its look says, in `Mono` when it is code (a code block's
or a code span's) and `Sans` otherwise, at its look's size
(`prose::Size`, the prose size's pixels at the scale times five
quarters or three halves, measured by `Metrics::advance_at`); without
faces every scalar is
the cell's, and the layout, the draw stream and every hit are the cell
model's exactly. A block's text wraps to the pixels its prefix leaves
by the same rule as plain text, a scalar's advance in place of a
column, a row holding a scalar at least, so its rows still tile the
shown text; a row is as tall as the prose line of the largest size on
it (`Metrics::line_at`, in font pixels rounded up), a cell at the least,
its baseline that line's, and text of a smaller size stands on it (as
`Metrics::top_at` places it, from baselines the list keeps per size so
painting takes no lock), so a heading's row is taller and a word of another
size on a row keeps the row's baseline. Pens are summed in `prose::UNIT`s
and rounded to pixels as prose rounds them, so one walk of a row
(`styled_walk`) gives painting, a press's byte, a link under the
pointer and its tooltip's span, and a message's laid width in whole
cells, the same measures. A press or a drag falls before the first
scalar whose middle lies past it, and a word or a link is the scalar
whose right lies past it; a mark of no width goes with the scalar it
follows. The list measures with its own `Metrics` from the faces it
was given; a raster that refuses those faces at a scale draws its
`Sans` and `Mono` glyphs on the cell at the measured pens, so an owner
gives the list and the raster the same faces. A draw sink must not call
back into the list: the walk holds the measures while it draws.
An excerpt section given styled text keeps its cut at `EXCERPT_ROWS`
and its more row.

A copy takes the source. A selection's start maps to the source byte
it shows, or the start of what a `put` stands for; its end, by the
shown byte before it, past the byte shown or to the end of what a `put`
stands for. So a copy holds the markup between its ends and none past
them, and a selection reaching into a stand-in copies what it stands
for whole. The line ending before a block stands for nothing, where the
source shown before it ends. A selection of the whole shown text copies
the whole source, its leading and trailing markup included, and a
message's copy its sections' sources: a copy is the Markdown as
written, never the rendering. A styled section is replaced whole, never
appended to (`Error::Styled`): its owner renders a reply again as it
streams, since a later delimiter may restyle earlier text. The
selection survives the replacement only where the section's shown text
before its points is unchanged; a point past the first change clears
it.

It is painted a character at a time at its pen: the prefix in
`LINE_NUMBER` ink, a cell a character (with faces in `Mono`, on the
text's baseline, clipped off the text), the code ground (`CHROME` on
paper, `PAPER` on a bubble)
across a code block's rows from past its prefix and under code spans,
the selection's ground over both under each scalar's advance, a link in
`ACCENT` ink with an underline a scale pixel high on the baseline,
struck text with a line through its middle, quiet text in
`LINE_NUMBER`, a tab as a space and another control scalar as the
raster's replacement, as on plain rows. With faces a glyph is a prose
`Glyph` at its pen and size, its top where its size's baseline meets
the row's, clipped to the text area and the row, which the raster sets
on its line's baseline (a strike as high above it as its size's
baseline is to the prose size's), so ink reaching past the line box
(at a half again the prose size at scale one, the top two pixels of a
bitmap stand-in for a scalar the faces lack) or behind the next
glyph's ground is cut; without
them it is the cell's text run. A click on a link answers `Outcome::Link` with its
message, section and link, whose target `Controller::link` gives: a
press on text, not extending and not paired with the click before, and
its release on the link with the pointer never more than `NEAR` scaled
pixels from the press, so a drag away and back, a word's double click
and a second click follow nothing; a selection a jitter made is left
empty. The owner decides whether to follow it, and resolves the target
before it sets the section's text again, since a new rendering may
number links anew.

### Pictures

The toolkit re-exports td-pixels as `picture` and its device-pixel
rectangle as `raster::Rect`. Layout and drawing use the same half-open
containment and intersection operations. The raster and rounded page
pictures composite fitted BGRA samples with `td_pixels::over_opaque`.
Pixel storage, resampling and compositing use only core, td-std and
td-alloc in production.

A section may show a picture (`Message::picture`): a
`picture::Picture`, eight-bit RGBA with straight alpha that its owner
decoded (td-agent's from td-png and td-jpeg), with the text a copy of it
takes, its alternative text or a reference to it. The toolkit decodes
nothing. A picture is at most `MAX_PICTURE_AXIS` (8192) on an axis and
`MAX_PICTURE_PIXELS` (16 Mi) in all. `Picture::new` takes ownership of
the decoded Vec without allocating or copying it. Picture and Fitted
do not expose infallible pixel-buffer cloning. Message clones share their
existing picture section; the list counts every picture's bytes, a clone
too, against `MAX_PICTURE_BYTES` (256 MiB), a budget apart from its
text's, and frees them as messages go.

A picture is drawn at its own pixel size, so a screenshot shows one to
one at any scale, unless that is wider than the section's columns or
taller than `MAX_PICTURE_ROWS` (20) rows: then it is shrunk to fit with
its aspect kept, never enlarged (`Picture::fit_size`). It lays out as
cell-high rows (`Shown::Image`, its row and its count), so scrolling,
anchors and the row budget treat it as text, each row drawing its slice:
one `Primitive::Image` placed at the text area's left, its top as many
rows up as the slice is down, clipped to the row. A bubble is as wide as
its picture needs. The list fits a picture on first draw, an area
average over premultiplied samples, each source pixel weighted by its
exact overlap with the output pixel, into the raster's byte order
(`Picture::fit`). The list draws through `Controller::picture`, using the
caller's reservation policy on a cache miss. It keeps the fit until the size it is drawn at
changes, so a resize fits it again and a repaint does not; the raster
blends the fit over what is drawn (`Raster::image`). A fit is never
larger than its picture nor than the columns by `MAX_PICTURE_ROWS` rows,
so the fits a list keeps are bounded by its pictures' budget; a fit's
pixels are reserved fallibly, with all overlap weights and sums computed
on the stack; a picture whose fit cannot be had is not drawn. A fit walks every source pixel, so it costs the picture's size
whatever it is shrunk to, paid on the first paint at a size.
`Picture::fit`, `Fitted::transparent`, and both exact fit methods take
the reservation policy of the caller for destination and intermediate storage.
`Picture::into_fitted` makes a picture its own fit at its own size, in
its buffer, with no allocation; `Fitted::fit_exact` area-averages a fit
to exactly the size asked, enlarging an axis where that is larger, each
output pixel weighted by its exact overlap with the premultiplied
pixels under it, so one within a single pixel is that pixel, none past
`MAX_PICTURE_AXIS` or `MAX_PICTURE_PIXELS`, nor of a fit whose pixels
are not its size. It averages an axis at a time, in whichever order
costs fewer overlap steps, through one pass between them:
`fit_exact_cost` says those steps and that pass's bytes before it is
made, so a caller bounds its work and its memory, and `fit_exact_until`
reads a stop at each row, giving none once it is set. `Raster::image_scaled`
draws a fit at a whole multiple of its size, exactly what `image` draws
of its exact fit at that size, with no copy made, each source pixel a
run: an opaque one filled, a clear one skipped, any other blended.
td-web's inline pictures fill the boxes a page lays them in
(td-web/DESIGN.md §10). A theme
leaves a picture's colours its own. An id names its list too: the owner
of two lists tags each (`set_picture_tag`), and `picture` answers only
its own tag's ids, so a composition asks each list in turn.

A copy of a message takes a picture section's text as it takes any
section's. A pointer over a picture stands in its section's text at the
start in the picture's upper half and at the end in its lower, by the
pointer's height over the placed picture, so a selection dragged into a
picture takes its text whole or not at all; above the view a picture
row stands at its text's start and below the shown rows at its end, as
a text row does, and `select_all` reaches a picture at either end. A
picture whose text the selection holds whole is framed in the
selection's ground, two scaled pixels deep, so a drag shows what a copy
takes; a picture with empty text is framed only when the selection runs
past it on both sides, as a copy takes it. A picture section holds
no text to change: `append` and `set_rich` refuse it (`Error::Picture`).

## Task-manager widgets

[td-taskmgr](../td-taskmgr/DESIGN.md) is a planned consumer. Menus and
confirmations, nonclosable resource tabs, charts, the split pane and tree
table are implemented as shared widgets. Process collection, history and
signal execution stay in the consumer.

All these widgets preserve the pure-input and semantic draw-stream seams
above. They introduce no filesystem access, process authority, external
crate or direct pixel writes. State-machine and draw-stream tests cover
their interaction contracts, with software pixel oracles at multiple
scales, clipped/narrow surfaces, focus loss and stale consumer data. Extend
shared primitives atomically where necessary; no temporary application
copy of a widget is an acceptable completion of this work.

## Editor core

The toolkit reexports the editor core and `entry_model` from the no_std
`td-widgets` crate. The geometry and control conversions use the original
error types from `td-font` and `td-encoding`.

td-mail, td-news, td-review and td-pass embed the same document pane
as td-editor. Its modules cover the text bounds and lossless
codec, the model and its transactions, the fill planner, the key
profiles, the layout, the clipboard capture, the dialog permits, the
controller and the scene, as `editor_text`, `editor_model`,
`editor_fill`, `editor_keys`, `editor_layout`, `editor_clipboard`,
`editor_dialog`, `editor` and `editor_render`, with their refusals in
`editor_error`.
`td-editor/DESIGN.md` remains the normative contract for it: the
document model and file safety, the input-controller contract, filling,
the reference renderer and "Embedding the document view". This section
holds the toolkit's side, including find history in `editor_search`.

The text codec's `insertion_in`, `decode_in` and `encode_in` take a
reservation policy. Each needs at most one allocation for its result.
Refusal returns `Limit`. Empty output costs no reservation.
`paragraph_in` and `auto_fill_in` apply the caller's policy to reflow
output and scratch space. The planner returns a complete edit or an
error before the model changes.
`Paste::begin_in` validates the target before admitting its single 1 MiB
transfer buffer. A refused reservation returns `Limit`.
The scene formats the status into fixed inline storage sized for the
longest profile and line ending, with room for both decimal positions.
The gutter measures and emits line numbers with the same allocation-free
decimal iterator the finder uses for entry counts.
`History::find_in` admits the next history entry and search command
before dispatch. Refusal leaves the selection and wrap state intact.
`Close` keeps up to 64 captured revisions and their discard decisions
inline. Opening the dialog and approving a tab require no allocation.

- All eleven modules are pure in the confinement test's sense: no
  environment, filesystem, network, process, clock or I/O access, and at
  most one test module, at the file's tail. Files, the clock, spelling,
  the control socket, replay and the reference preview stay td-editor's.
  The scene takes a spelling checker's status and marks as borrowed
  values, not td-editor's spelling state, and a host's inks the same
  way (`Scene::inks`, td-editor/DESIGN.md "Implemented
  reference-renderer contract").
- Permits bind an editor and a revision across the crate boundary. A
  `RevisionPoint` carries a private owner token only its `Editor` mints,
  and its tab and revision are read through accessors, so a consumer
  cannot retarget one; a compile-fail example pins that. `Discard` and
  `Reload` are made only through the dialog flows here, `Close` and
  `Conflict`, and their `apply` stays crate-private, so a consumer can
  hold, check and hand back a permit but never forge or apply one. The
  flows record a decision; the user's consent behind it is the
  embedder's to ask for, as it was td-editor's window's before the move.
  The one discard without a permit is `Event::Clear`, a lock that forgets
  every document, dirty or not, at once; it is for a host that locks,
  td-pass, and td-editor's confinement test pins that the editor never
  sends it. What td-editor reached as crate-private before the move is
  public now because it is another crate, except the model's `open` and
  `missing_file`, which consumers reach through the controller's events
  and which stay crate-private.
- Editor types remain under the `td_ui::editor*` module paths. Only
  td-editor reexports `Error` as its own.
- `Controller::generation_for_test`, `cfg(test)` before the move, is
  test support, public because a consumer's tests are another crate: it
  sets the staleness counter so they can reach its exhaustion. The
  confinement tests in td-widgets, td-ui and td-editor hold production
  sources to never calling it.
- A pane can hold a document whose text is its own, as a td-pass vault
  entry's is (`td-pass/DESIGN.md`, "Notebook"). `Event::Fillable`
  cleared refuses Fill Paragraph and turning Auto Fill on, turns Auto
  Fill off, and ignores the fill chord as a read-only document ignores
  an edit, so visual wrapping is the only wrapping and no newline is
  inserted. `Snapshot::capture_selection` takes the selection alone,
  never the caret's line, for a host whose copy and cut take exactly
  what is selected. `editor_search`'s `History` gives the pane the
  editor's find: literal, from the selection, stopping at the end
  before a repeated find wraps; td-editor keeps only its minibuffer
  prompt. Line endings are the codec's: a document keeps the one
  ending it was loaded with, LF or CRLF, and mixed endings are
  refused; inserted and pasted text is held with LF, its CRLF pairs
  folded, and saved with the document's ending; any other control
  character but tab, or invalid UTF-8, refuses a paste whole. A
  selection capture carries the document's own ending, so a copy from a
  CRLF entry is its stored bytes; the line capture the editor's window
  uses keeps LF. `Event::Clear`, for a lock, forgets every document with
  its undo and redo history, its views and the input state, leaves the
  gutter and scrollbars as a fresh controller's, and gives the editor a
  new identity, so every `RevisionPoint` and dialog flow held before is
  stale; tab IDs and the generation keep counting. Whenever the model
  frees a document's text or a history transaction's text (a close, a
  discard, a reload's replacement, history eviction or redo truncation,
  a clear, the editor's drop) it zeroes the buffer across its whole
  capacity first, and a find `History` does the same with its query.
  Buffers a growing string left behind earlier are out of reach, and so
  are copies outside the model: a host's `Snapshot` and `Paste`, and
  the transient strings an insertion passes through. This is best
  effort, not erasure. Spelling was never the core's.
- The toolkit tests the public paths in `tests/editor_core.rs`,
  `editor_layout.rs`, `editor_render.rs`, `editor.rs`, `editor_clipboard.rs`
  and `editor_policy.rs`. `td-widgets/tests/confinement.rs` pins the
  controller's half of td-editor's caret-tick fence. `editor_search`
  carries its history tests.
  td-editor keeps the replay wire's, the real binary's and its window's.

## Outline faces and the glyph atlas

Before this section every td-ui consumer and td-term drew text from one
bitmap face: Unifont's 8x16 cells, pixel-doubled at scales above one. This
section adds a second kind of face, a TrueType outline covered with
antialiasing at the surface's own pixel size. The first such face is
JetBrains Mono Nerd Font. The bitmap face stays as the fallback and as the
face of the compositor's attention request raster (its attention notice
keeps the compositor's own compiled-in glyphs); the rest of the compositor's
chrome draws the outline face (td-compositor/DESIGN.md, "Chrome text"). The
work is ordered so that a GPU backend, when td has one, reuses the same
model as the CPU raster (see "The GPU path" below).

### The face

The first outline face is the Mono variant, `JetBrainsMonoNerdFontMono`,
from the Nerd Fonts v3.5.1 release. The Mono variant holds every icon to
the single advance, so the icons fit td's cell grid. Its measurements:
1000 units per em, a 600-unit advance, a 1020 ascender, a -300 descender,
no line gap and 12608 glyphs, all quadratic `glyf` outlines. Its Unicode
map is cmap format 12, because the Material Design icons sit in plane 15
(from U+F0001). So a scalar-to-glyph lookup must cover every plane, not
only the BMP.

At 13 pixels per em the cell is 8x17, close to today's 8x16. At 16 it is
10x21. Cell metrics come from the face, not from constants. Bold, italic
and bold italic are that release's own files. The terminal's fake bold
smear and italic shear remain only for the bitmap face.

Its ligatures are never applied. td-ui maps one scalar to one glyph through
the character map and reads no `GSUB`, so the calt ligatures do not
change what a cell shows. Hinting programs (`fpgm`, `prep`, per-glyph
instructions) are skipped and never executed, and coverage is unhinted
linear area. Kerning (`GPOS`, `kern`) is not read, since a monospace face
has none that matters on a grid.

### Delivery and trust position

The Unifont face is committed as generated Rust source (see
`td-compositor/assets/PROVENANCE`). That route does not scale to this
face. Each style is 2.5 MiB, about 5 MiB of hex per style as source. Target
recipes stage sources as strings, so `include_bytes!` of a binary is not an
option either. The face is therefore data. A recipe fetches the release
archive as a fixed-output source by its upstream URL and SHA-256 (the
recipe `jetbrains-mono-nerd-font`):

```text
https://github.com/ryanoasis/nerd-fonts/releases/download/v3.5.1/JetBrainsMono.tar.xz
sha256 04d5e8f903693f9dd13e16f867e994834e681eb3c72c0d337a770dcda09010cf
JetBrainsMonoNerdFontMono-Regular.ttf
sha256 f2a5ea6cfab397445ffab00c0370927b66d61e560a05db5db271b42006381c1a
OFL.txt
sha256 30f0c136e3c88e422d0791acd97238870f9054a9729bc34cf2ff0d4ed8cac4ad
```

The recipe copies the four Mono styles, `OFL.txt`, the release's
`README.md` and the notices below into `share/fonts/jetbrains-mono-nerd`
of its output, and builds nothing. The image carries that output read-only
and names it `/etc/fonts/jetbrains-mono-nerd`, an immutable `/etc` link
into the store. `static-runtime` carries a copy at
`files/etc/fonts/jetbrains-mono-nerd`, and td-jail binds the runtime's
`files/etc/fonts` at `/etc/fonts`, so a jailed program reads the face at
the path an unjailed one does. A consumer reads a style's bytes once at
startup from that path and hands them to `sfnt::Font::parse`. The pure
modules never open a file. A missing or refused face falls back to Unifont
and says so once, naming `./install-fonts`; a program never fails to
start because the face is missing.

A program run on another host, from a checkout, has no such path. So
`face_file::find` looks in order in `/etc/fonts/jetbrains-mono-nerd`,
then in `fonts/jetbrains-mono-nerd` under the XDG data home
(`$XDG_DATA_HOME`, else `~/.local/share`), and then under the font
roots: the data home's `fonts`, `~/.fonts`, and `fonts` under each XDG
data directory (`$XDG_DATA_DIRS`, else `/usr/local/share` and
`/usr/share`). The no_std `Roots` builds the ordered places from Unix
bytes, keeping the first depth of each path under host path equality.
The host receives an empty list on storage refusal. An empty search
list reports storage refusal. The search takes the first directory
holding the regular style as
a regular file. Each root is walked a level at a time to depth 4, each
level in name order, so the answer does not depend on the order a
directory lists its entries in. Hidden names are skipped, so a staged
install is never taken. A symbolic link to a directory is followed,
since a Guix or Nix profile's font directories are links, and the depth
bounds a cycle. The whole search reads at most 16384 directory entries,
and the one entry read past that stops this walk and every later one.
The no_std `td_widgets::font_search::Search` controls level order and
counts entries before filtering. It sorts each parent's children in
place and reuses two levels of storage across roots. The host supplies
directory entries, follows directory links and tests the regular name.
The search opens only the files the consumer then reads. Those are
host paths. The host reports metadata and supplies a nonblocking open.
The no_std reader checks for a regular file within the bound before
calling open and again on the descriptor. A pipe swapped in between
the two can neither hold a program's start nor be read. The reader
uses the opened length as a storage
hint and checks the actual count, probing at most one byte beyond the
limit. It returns no partial data. The host reports the path and OS code
or error kind on I/O failure, and an empty message on storage refusal.
On the image and in a jail the first place answers.

`./install-fonts` (`td-builder install-fonts`) puts the pinned faces in
the data-home directory. It builds `td-recipe-eval` with the host's
cargo and has it print the font recipes' plan, a list of faces, this
one and those of "Proportional faces" below. Each face is its
directory, then either a release archive's pin with the members copied
from it or the pins of files placed each at its path, then each
notice's pin and path. Directories that are one another's, or nested,
and a path a face places twice are refused. A pin found in the shared
sources cache (`~/.td/sources`) with its digest is used as is. A cold
one is fetched by the checkout's td-net, verified and moved into the
cache. Every pin of every face is verified again before any is read.
An archive is unpacked by the reader the recipe's `unpack` step uses,
and its members, regular files only, or the pinned files, and the
notices are staged beside the face's directory. Only once every face
is staged is each staged directory put in its directory's place, so a
face that cannot be staged changes none. Each installed directory is a
recipe's output directory, notices included. Scratch, staged and
replaced directories are hidden and named for the installing process,
and those of an install that was killed are swept by the next.

A face found under a host font root is whatever the host packaged under
the regular style's name, not the pinned bytes. It is parsed under the
same bounds as any other input, so it can only change what a glyph looks
like; nothing executes it. For Noto this is the likely case on a host
without `./install-fonts`: Debian's `fonts-noto-core`, for one, ships
`NotoSans-Regular.ttf`, hinted and of its own release, under
`/usr/share/fonts`, and its metrics, not the pinned ones, then lay out
the prose.

A compiled TTF is not source: JetBrains builds it with fontmake from
`.glyphs` sources, and Nerd Fonts patches it with FontForge. Neither
toolchain is in td's graph, so td cannot rebuild the face. It is not an
executable either: td never runs its bytecode, and no program but td-ui's
reader parses it. It is read at runtime, never embedded, so it is not a
compilation input. TRUST.md names it pinned upstream data: unmarked,
because nothing executes, links or loads it as code, and reached only as
bytes a td-built program parses under its own bounds.

Licences: JetBrains Mono and the patched faces are under the SIL Open Font
License 1.1 (`OFL.txt`). The release's `README.md` names each icon set
Nerd Fonts merges in, with its upstream, version and licence. Both ship
beside the faces. The release archive carries no icon-set notices, so the
recipe also pins, each by its URL at the `v3.5.1` tag and SHA-256, the
notices the Nerd Fonts repository carries there, and ships them under
`licenses/`: the repository's own `LICENSE` and those of Codicons and
Font Awesome (CC BY 4.0 for the icons), MaterialDesign (the Pictogrammers
licence, naming Apache 2.0), Octicons, Powerline Extra and Powerline
Symbols (MIT), and Pomicons and Weather Icons (OFL). The repository
carries no notice text for Devicons, Font Awesome Extension, Seti, the
IEC power symbols or Hack's extra glyphs (each MIT upstream), for Font
Logos, which the README lists as unlicensed, or for the Apache 2.0 text
MaterialDesign's names by URL; for those the README's attribution and
that URL are what ship, and pinning the texts from their own upstreams
is a separate reviewed change. The notices travel as files beside the
faces, in the image and in `static-runtime` alike; a program with a
`--font-license` output names that directory beside the embedded
Unifont texts once it reads the face (increment 21).

### Reader and coverage

`sfnt` is td-font's bounded, pure TrueType reader (td-font/DESIGN.md
§1), shared with td-pdf; td-ui re-exports it, and its behaviour is still
tested here, by `tests/sfnt.rs` through that re-export, where the
encoded fixture fonts and the rasterizer they are drawn by live.

`coverage` and `stroke` are td-coverage's rasterizer and stroker
(td-coverage/DESIGN.md), shared with the PDF painter; td-ui re-exports
both as `td_ui::coverage` and `td_ui::stroke`, and their behaviour is
still tested here, by this crate's golden masks, fills and stroke oracles
through that re-export.

### The atlas executor

The draw stream does not change. The seam under "Invariants" holds: a
`Glyph` names a Unicode scalar and a style, never a bitmap. So widgets,
scenes, `driven`'s text read-back and every draw-stream oracle are
untouched by the face. The change is below the seam: `Raster` executes a
`Glyph` through an outline face when it is given one.

Both `Atlas::new` and `Atlas::with_keys` take a reservation policy
and return a refusal if the coverage page or the fixed shelf array
cannot be allocated. A reset retains both. Each nonempty mask needs
one row plus its gutter, so at most 512 shelves are needed. Key map
nodes still allocate on insertion. Pinned font loaders propagate a
refused allocation as an empty error string. The startup adapters
report the refusal with static text and fall back to Unifont.

Per-frame text cost must not include rasterizing. `atlas` is one 8-bit
coverage page of fixed extent, shelf-packed. Its entries are keyed by face
style and glyph at the page's pixel size, and each entry records its
rectangle and bearing.

The executor looks each scalar up in the face's character map. It covers
the glyph into the page on first use and blends it from the page after
that. A scalar the bold style lacks is covered from the regular one, and
one the face lacks draws from its stand-in (see "Stand-in glyphs") or
the Unifont face, as it does today. When the page is full it resets
whole under a new epoch and fills again from the draws that follow, so
its memory is bounded by its extent. The page reports the band of rows
written since it was last taken, which is exactly the sub-image a GPU
backend uploads.

The blend is `background + (ink - background) * alpha / 255` per channel,
using the `GlyphStyle`'s explicit background. The executor never reads the
buffer back. This keeps the bitmap face's rule that fringe colours derive
from the explicit background a caller paints, and it means a repaint is
independent of old pixels. It is also exactly a GPU fragment shader with
blending off, so a CPU frame and a GPU frame of one draw stream are
pixel-identical by construction. Zero coverage writes nothing, as an unset
bitmap pixel does. A weight is no bold: `Weight::Medium` is the bitmap
face's body text, its fringe thickening a thin face. A glyph's
`font_style` picks the outline's style through `Face::glyph`, which
resolves it to what the face has (bold italic to italic, then bold, any
to regular); the bold, italic and bold italic styles are each covered at
its own file's units per em. On the bitmap face, which has one style, a
bold glyph lights the column right of each lit pixel and an italic one
leans its top half a pixel right, td-term's own bitmap rendition, both
clipped to the cell; Medium's fringe follows the shape so drawn.
td-term reads the atlas directly (see "td-term"). An entry is valid
in the epoch that placed it, and any miss may reset the page: a GPU
backend holding a frame's entries compares epochs. Each entry's gutter is
zeroed as it is placed, so a sampler filtering across its edge never
reads a retired glyph.

The exact-pixel oracles and `--preview` checksums pin the bitmap backend,
so the executor is opt-in per raster. It paints each glyph in the face's
cell from the draw's origin, so a composition must lay glyphs out on that
cell: a consumer opts in with a face fitted to its grid (see "The grid
fit") or with runtime cells, and its oracles move when it does. At the largest sizes a page holds few glyphs, and a
scene needing more than a page resets it every frame; that is bounded
work, not a fault, and a larger page is the remedy if a consumer meets
it.

### The grid fit

Every widget consumer lays text out on the bitmap face's 8x16 cell,
scaled (td-term, given a font size, lays its grid on the face's own cell:
see "td-term"). Runtime cells (below) would replace that grid; until they
do, `Face::fit`
fits an outline face to it, so a consumer takes the face with no change
to its layout, hit testing or draw stream. The fitted size is the
largest, fractional, whose advance fits the cell's width and whose em
fits its height: the Mono face is 13.3 pixels per em in the 8x16 cell
and 26.7 in the 16x32 one, its advance filling the width exactly, so box
drawing and block elements meet across columns. The advance is centred
across the cell and the line box (ascender to descender, 1.32 em for
this face) down it, the baseline below the cell if a tall line box
leaning up puts it there. What the line box holds past the cell is
clipped with it: box drawing, which spans the whole line box, still meets across
rows, and only the extremes of accents and descenders are lost. A scalar
the face lacks draws exactly as the bitmap raster draws it, since the
cells coincide.

`typeface::Typeface` holds the style bytes once, shared, and fits a face
at the scale asked for, refitting when it changes, so one atlas is held.
`pinned_face::load` reads the regular style from the directory
`face_file::find` finds (see "Delivery and trust position"), which is all
a program drawing no bold or italic glyph needs; one that draws them
(td-agent's transcript) reads the four with `load_styled_or_note`, and
td-term reads them as its own face. The no_std `td_widgets::pinned`
module orders each family's reads, stopping at the first failure. Both
four-style fits identify the pair that failed, upright or slanted.
The host supplies the directory and file names. It writes the file
or pair directly into a fallible diagnostic. A storage refusal returns
an empty error and the reporting loaders use a static reason.
A program calls `load_or_note` at startup with the value of
`TD_UI_FACE`, which it reads as it reads the Wayland endpoint's
variables. The no_std `td_widgets::pinned::load` applies that choice to
the regular, styled, terminal and prose loaders. With `bitmap` it calls
neither the directory lookup nor the reporter. A failed outline load reports the
Unifont fallback once on standard error. A failed proportional load
reports that prose draws on the cell, which may still use the outline
monospace face. Both messages suggest `./install-fonts` and the program
starts. In-process tests and still-image previews never load it. The
face reaches a window only when handed to it (`window::run`'s typeface,
`Window::with_typeface`), so every in-process oracle and `--preview`
checksum stays on the bitmap face, and each native-compositor harness
starts its live window with `TD_UI_FACE=bitmap`, so its captured frames
match those oracles on a machine that has the face as on one that does
not.

### Runtime cells

`CELL_WIDTH` and `CELL_HEIGHT` are constants because the bitmap face fixes
them. Runtime cells (increment 25) make them a `Cell` value derived from
the face at the surface's pixel size, so a face can be drawn at a size
the grid does not fix:

- the cell width is the rounded advance of `0` (else `M`);
- the baseline is the rounded ascender;
- the cell height is that plus the rounded descender and line gap.

Consumers thread that value through layout, hit testing and painting in
place of the constants. The glyph is rasterized at the device pixel size
(the base size times the integer scale), not drawn at 1x and doubled.

A scalar the face lacks falls back to its stand-in or the Unifont glyph,
centred in the cell. Wide cells (CJK) remain a separate decision;
td-term/DESIGN.md §2 already excludes them from the terminal profile.

### Stand-in glyphs

Some single-cell scalars that TUIs print as status marks and spinner
frames are missing from the pinned Unifont. Unifont draws them 16 pixels
wide, and the single-width import drops those glyphs. JetBrains Mono
Nerd Font lacks them too. A coding agent's `⏵⏵` mode line, `⏺` and
`⏸` marks and `✢ ✳ ✶ ✻ ✽` spinner are examples.

td-font's `style::stand_in`, re-exported as `font::stand_in`, maps each such
scalar to a glyph of like shape, for example `⏵` to `▸`, `⏺` to `●`, `⏸` to `‖` and `✔` to `✓`. The spinner
frames map to `+ * ⋆ * ⊛`, so neighbouring frames stay distinct.

`Face::glyph` tries the scalar in its style and then in regular before
it tries the stand-in, and caches the result under the scalar.
`Font::index` tries the stand-in before U+FFFD. So every td-ui draw
through either face takes the stand-in, not only td-term's. The
compositor's attention prompt draws only what `Font::covers` reports,
and that is unchanged, so no stand-in reaches it. A scalar with no
stand-in draws the replacement box as before.

The table holds only scalars Unifont lacks, so a stand-in never
replaces a real Unifont glyph. Every stand-in is a glyph Unifont
carries and has no stand-in of its own. Tests pin both properties
against the committed face. The pinned JetBrains Mono styles were
probed to carry every stand-in. No test pins that, since no test reads
that face, but an outline face lacking a stand-in still draws Unifont's.
The table reads no other face and is not a fallback chain. Adding an
entry is a reviewed change to that table.

### td-term

td-term is its own crate over the toolkit (`td-term/DESIGN.md`). Its
renderer is td-ui's `vt_render`, which paints cells straight into the
XRGB buffer over the bitmap `Font` rather than as a `Composition`, and
draws each glyph the pinned outline face has through that face, on its
cell (`vt_render::cell_size`): the bitmap font's when the face is fitted
to it, the face's own when td-term is given a font size:

1. At startup td-term loads the four styles through
   `pinned_face::styles_or_note` unless `TD_UI_FACE` is `bitmap`, which
   reads them through `face_file` from the directory its search finds
   and fits them to the 8x16 cell with `Face::fit` and `with_slant`, or,
   given a font size, covers them at it with `Face::sized` on the cell
   the face's metrics give, as runtime cells (above) derive it; on any
   failure it says so once, naming `./install-fonts`, and td-term draws
   with Unifont. Its font chords step the face through `vt_render::Zoom`,
   which resizes it from the bytes it holds.
2. `vt_render::render_with` draws a cell through the face when the face
   has its scalar: the cell's ground, then the glyph's coverage from the
   atlas page blended from the ground toward the ink and clipped to the
   cell, then the rules. The terminal's attributes map as follows:
   - bold, italic and bold italic select those styles through
     `Face::style`, falling back to what the face has;
   - faint and inverse stay colour operations, applied before the blend;
   - underline and strike keep the cell's rows, at the same distances from
     its bottom and middle whichever face draws it.

A scalar the face lacks is the bitmap painter's own glyph, its bold smear
and italic shear included, centred in the face's cell as runtime cells
centre it, and the cursor and the bell are unchanged; a fitted face's
cell is the bitmap one, so there it is exactly the bitmap cell.
The painter reads the atlas page directly rather than through a td-ui
`Composition`: the page and its entries are what a GPU backend uploads
and samples, so the GPU path takes the terminal's glyphs as it takes the
raster's.

The terminal reports no pixel size through `TIOCSWINSZ`: its pixel
fields are zero (td-pty's `grid_size`), whatever the cell.
The compositor's chrome fits the outline face to the same cell, through
td-font's `sfnt` and `style`, `coverage` (td-coverage's
`src/coverage.rs`, with its `src/std_math.rs` as `math`), `atlas`,
`face` and `face_file` mounted by path (td-compositor/DESIGN.md, "Chrome
text"). The toolkit re-exports `atlas` and `face` from td-coverage.
The shared no_std modules use `core` and td-std's `vec`, `collections`,
`string` and `sync` (td-font/DESIGN.md §2, td-coverage/DESIGN.md §1).
`allocation` is td-alloc at the crate root. The compositor mounts it
there and td-recipe-eval
takes td-engine's mount of it. `coverage` states its region bound
itself rather than reading `picture`, and a test holds the two equal.
td-recipe-eval mounts them as well, to draw the status bar text its
`native-boot-live` screen oracle expects. td-term/DESIGN.md §3's rule that
host tests and the target consume the same face bytes holds for Unifont.
`vt_render_spec.rs`'s PPM oracles stay on `render` and the bitmap face;
the outline painter's oracles use fonts the tests encode (td-font's `tests/fonts`,
mounted by path), and the image check is what realizes the pinned face.

### The GPU path

Rendering belongs to the client. The compositor can import complete
linear images through Linux DMA-BUF and composite them with `td-gpu`.
The native graphical session can open its selected render node.
Confined applications have separate grants. On other distributions
the host decides access. See `applications/hardware-rendering.md`.
The toolkit opens no device and takes no display-control descriptor.

The caller supplies a verified render node's device number and optionally
its physical GPU's primary device number. Never choose a device path
from feedback. Bind the lowest matching global once at version 4.
Host and compositor must agree on the main device and at least one
tranche with explicit linear XRGB8888. A complete feedback update
replaces that decision. A withdrawn global or invalid feedback disables
the binding for this connection. Continue draining table descriptors
and outstanding import replies and releases. Missing support, a failed
import or an ineligible frame permits the ordinary SHM path. A partial
protocol send ends the connection.

The format table event carries one size word and one descriptor.
Check the schema before waiting. Read whole 16-byte records from a
regular file, at most 64 KiB, positionally at offset zero. Check each
dedicated output file's actual length against its stride and geometry
before sending its descriptor. The host guarantees that the file is
a DMA-BUF and that rendering has finished before presentation.

The terminal's `vt_render::glyph_grid` prepares bounded glyph masks,
a coverage palette and cell indices for the client compute encoder.
For equal surface and cell dimensions, `GlyphGrid::damage_since`
compares the palette, indices and the masks those indices select.
A changed palette can affect the margins and requires full damage.
A mask change affects every cell using that slot even when the index
is unchanged.
The CPU raster is the pixel oracle. A widget window can opt in with
`window::TextRenderer`. Its application supplies the driver and a stable
private image per import slot. The toolkit probes once after binding
on a connection offering DMA-BUF v4. It owns import, release and
fallback. A callback does not release an image. Keep pending and busy
slots through resize and feedback changes. Discard stale slots on
release and stop using the driver on an import or rendering failure.
The presenter sends complete frames. An unsupported size or absence of
a released SHM buffer at that extent uses the ordinary presenter for
that turn. It checks storage before calling the handler. A new import proceeds alongside
SHM presentation and becomes eligible for the next paint.

For these windows the painter uses at most 32 MiB of scratch including
a 16 KiB prefix for the [mixed text format](../td-gpu/DESIGN.md#mixed-text-and-graphics).
Keep atlas coverage and a ramp number for the first sixteen outline
ink and background pairs. The GPU selects their final colors. Extra
styles, bitmap glyphs, fills and pictures use literal opaque colors.
Transparent coverage leaves previous pixels alone. Resolve a picture's
underlying text before CPU image blending. If driver use fails after
painting, resolve the same scratch into SHM and reuse its description
without calling the handler again. Windows requiring pixel scrubbing
must keep the ordinary SHM presenter.

When two complete mixed frames fit in that scratch budget, alternate
between them. After a successful DMA-BUF commit, retain its encoding
for comparison with the next frame of the same size. With equal ramps,
report the band from the first through the last differing pixel row.
An unchanged frame damages one row for callback pacing. A changed
ramp, resize, SHM fallback or missing baseline requires full damage.
Render every released image in full because its last use may predate
the previous surface commit. Supply the previous encoding to the driver
for upload comparison only when reusing that same slot. Discard its
history with the image.

The CPU renderer retains these properties:

- a glyph is rasterized once per face and size;
- a frame's text is a bounded blend per cell;
- damage confines frames to what changed: td-term repaints, writes and
  damages only the rows that did (`vt_render::render_changed`,
  `Client::present_changed`).

Measured on the Mono Regular face, every one of its 12608 glyphs parses
and covers in about 30 ms at 16 pixels per em. A frame needs only the
glyphs it shows, once.

## Proportional faces

**Status: increments 38 to 42 landed: the faces are pinned, delivered,
found and loaded, and td-ui measures, wraps and draws prose in them, at
the prose size or any size within a bound (see "Sizes").
td-web, its first consumer, draws its pages in prose (td-web/DESIGN.md
§5, its increment 5); the shared message list draws a styled section in
prose when its owner gives it faces, as td-agent's transcript does
(Shared message list, Styled sections).** Every face above lays text on a
cell: one advance for every scalar, glyphs clipped to it. Prose reads
better in a face whose glyphs take their own widths, and td-web, which
shows documents, needs one. This section adds two proportional families
beside the monospace one, a way to measure and wrap text in them, and
the glyph semantics that draw it. Nothing here changes how a cell
consumer draws.

`prose::FontData` owns validated, shared style bytes. Validation checks
cell geometry without constructing a raster face. A renderer takes the
data through `Faces::from_data`, and a layout takes the same data through
`Metrics::from_data_in` with its cache budget.

Prose uses td-font's borrowed `Family` and `Measured::lookup` to choose
a glyph source on a measurement-cache miss. The fixed cell path and the
cache belong to td-ui.

td-font’s `metrics` module scales font units to subpixels and rounds the
accumulated pen. Prose wrapping and raster placement use the same units.
It also computes the line shared by the Sans and Serif faces. td-ui supplies
the bitmap line when neither face is available. For culling, td-ui passes
all available styles’ outline bounds and the scaled bitmap cell to
`LineBox::ink_reach`.

### The faces

Noto Sans and Noto Serif, release 2.015, the static unhinted TrueType
files of Noto's distribution repository in four styles each (Regular,
Bold, Italic, BoldItalic). Each covers Latin, Greek and Cyrillic in
about 3,880 glyphs at 1000 units per em, a 1069 ascender, a -293
descender and no line gap, with a format 12 character map and
quadratic `glyf` outlines that `sfnt` already reads. They carry no
hinting programs, and their kerning is in `GPOS`, which td-ui does not
read, so text in them is unkerned (see "Not yet").

They are pinned upstream data (TRUST.md), each file on its own by its
URL at the distribution repository's commit and its SHA-256, with
`OFL.txt` from the source repository at the release's tag (the recipe
`noto-fonts`):

```text
https://raw.githubusercontent.com/notofonts/notofonts.github.io/28b15b4b43b7bed62b5cf6e6b0b5ff5846270535/fonts/NotoSans/unhinted/ttf/NotoSans-Regular.ttf
sha256 f3961a9cde016d41a4879aecda1474d3a36d6bf54fa0e4643de029cc2248b0e8
NotoSans-Bold.ttf        87cb2d84472a7d66da659ee47b6cdb9552326e8c128245231f191b6ac72529d9
NotoSans-Italic.ttf      678288f868807d4d64a6f3b51466871d117d915780381ce9d0ed4b3bcbd06d37
NotoSans-BoldItalic.ttf  3d367743f371f28671d2764e911a53d7c20ec9b6aa8791d059e7090389fc52a5
NotoSerif-Regular.ttf    a15cfbbc1539d707115111d672d590a3d70d4f74b4c0a315956da20ae19a14e1
NotoSerif-Bold.ttf       24ad531e6b05ddad8c3d89572d2c93eb86a6b74e652ce7ee3c3e171de68e84c3
NotoSerif-Italic.ttf     c4b3c971741ecdb40f5a443bce754e8fe91efe761b6ea10c92be7c3597cdadc4
NotoSerif-BoldItalic.ttf 1bc4f86502eaa368718f6192bee022ea9a703d5af1c18b7d291212657b63074a
https://raw.githubusercontent.com/notofonts/latin-greek-cyrillic/NotoSans-v2.015/OFL.txt
sha256 cee9892f9f0cc8fe882c9e9537ee6a89621d86ee7ceaf70b02e2b2b1c25c061a
```

The archives Noto releases hold every build of every face (117 MiB for
Sans); the eight files are 3.5 MiB. Both families are under the SIL
Open Font License 1.1, whose text is the same at both families' tags.

### Delivery

The recipe copies the eight files and `OFL.txt` into `share/fonts/noto`
of its output and builds nothing. Everything "Delivery and trust
position" says of the monospace face holds for this directory under its
own name: the image links it at `/etc/fonts/noto`, `static-runtime`
carries it at `files/etc/fonts/noto` (td-jail binds the whole
`files/etc/fonts`, so a jailed program reads it at the same path), and
`./install-fonts` installs it under the XDG data home at `fonts/noto`
beside the monospace face. `face_file` finds a family by its directory
and regular file, `Family::MONO` the monospace face's and
`Family::SANS` and `Family::SERIF` in `noto`, in the same places, order
and bounds. The install plan is a list of faces, each a directory and
either an archive with members or pinned files, and notices; this
directory's face is pinned files, `OFL.txt` its notice.

A program reads the two families once at startup with
`pinned_face::prose_or_note`, passing its `TD_UI_FACE` value and the
monospace `Typeface` it loaded, if any: each family is read from the
first place holding its regular style (both families' places are the
same list), all four of its styles from that directory, and handed to
`prose::Faces::new`, which refuses a style that does not parse, or a
family that does not size at the prose size at scales one and four, by
family and style; the loader names the file. A missing or refused
family is the whole set missing: the program says so once on standard
error, naming `./install-fonts`, and its prose draws on the cell. The
loader shares the monospace typeface's style bytes through
`Faces::set_mono`. If a prose size fails, it reports the failure and
keeps the proportional faces. `bitmap` reads and says nothing. A
host-packaged Noto found first is parsed under the same bounds and only
changes the measurements and the glyphs (see "Delivery and trust
position").

### Glyph semantics

`GlyphStyle` gains a `family`, a `raster::TextFamily` (so named apart
from `face_file::Family`), `Cell` by default, so every constructor and
every draw stream that does not name one is unchanged: a `Cell` glyph
draws as above, in the monospace face's cell. `with_family` sets it. A
`Sans`, `Serif` or `Mono` glyph is prose: drawn with its pen at the
draw's `x` and the line's baseline at `y` plus the prose line's baseline
(`Metrics::line`), clipped only by the draw's clip, not to a cell, at the
prose size, or at the size its style names (`GlyphStyle::size`, see
"Sizes"), the baseline then that size's line's. `Mono` is the
monospace face's outlines on a prose line, for
code inside a page: its advance is the face's one advance (that of `0`,
else `M`) at the glyph's size, and its baseline the line's. Without the
prose faces (none loaded, `TD_UI_FACE=bitmap`, every in-process test) a
prose glyph draws exactly as a `Cell` glyph does. A `Glyph` still names
one scalar and a style, never a bitmap, and the draw-stream oracles see
prose as they see cells. `driven`'s read-back reads prose as its text,
a scalar a cell ("The semantic seam"); on the cell (no faces,
`TD_UI_FACE=bitmap`, every in-process test) that is each glyph's own
cell, save that a wide stand-in takes one cell, not its two.

A prose consumer can add td-font's optional 16×16 bitmap table with
`Faces::with_wide`. Draw its fallback at the bitmap baseline and
whole scale of the size, applying style across both halves of each
row together. The table affects neither terminal nor other fixed cells.

A raster draws prose from `prose::Faces`, lent with
`Raster::with_prose` (the window's `with_prose`, or
`window::run_with_prose`): Sans and Serif in their four styles and, when
the program has it, the monospace face, each sized at the prose size
with an atlas page of its own (three pages beside a widget window's
fitted face), made on first use and remade when the scale changes,
and a glyph of another size from a face at that size on the pages of
other sizes, at most `prose::PAGES` within `prose::ATLAS` (see
"Sizes"). A
page is the 1 MiB one of "The atlas executor": at scale four, 64 pixels
per em, it holds about 350 glyphs, so a frame drawing many scalars in a
family's four styles can reset that family's page every frame. That is
bounded work, not a fault, and a larger page is the remedy if a
consumer meets it. Which
face draws a scalar is what `Metrics::source` answers, the same
measurement a consumer lays out with: the family in the glyph's style,
as `Face::style` resolves it, else its regular; else the monospace face,
in its style or regular, else its stand-in (`font::stand_in`); else the
bitmap face, its baseline (14 of its 16 rows, `CELL_BASELINE`) on the
line's. A scalar a proportional family does not map reaches the
monospace face before any stand-in is tried, since `Metrics` asks the
family only for what its character map holds. A glyph a family maps but
whose outline it refuses falls back as `Face::glyph` does, through its
regular style and then that family's own stand-in, and only then to the
next face, at the advance measured. Each glyph
takes the advance of the face that draws it: the monospace face's one
advance, or `CELL_WIDTH` at the scale for the bitmap face.

### Measuring and wrapping

`prose` is pure. `Metrics::new(faces, scale)` answers, at the
surface's scale, `advance` (a scalar's advance in a family and style, in
`UNIT`s, 1/64 of a pixel), `source` (which face draws it), `width` (a
run's advances summed, then rounded) and `line`, a `LineBox` holding
both families: its baseline the higher of Sans's and Serif's regular
ascenders, its height that ascender down to the lower of their
descenders, each summed in `UNIT`s and rounded once; `Mono` takes the
line's. `Raster::metrics` lends the metrics the raster draws prose
with, the ones its faces hold at its scale, whose remembered
measurements last as long as those faces at that scale (the cell's
without faces), so measurement and drawing agree and a paint measures
without a copy; a consumer laying out outside a paint builds the same
from the window's shared `FontData`. Both use `td_font::prose::Metrics`.
It remembers at most `MAX_MEASURES` family/style/scalar keys in a
fallible open-addressed cache and then starts again. Each slot retains
the headless glyph measurement, including its own units per em, and its
advance at the default size. Other sizes scale that same measurement. Its slot array grows
from 128 to twice that key bound, admitting old and new arrays during
replacement. `Metrics::new_in(faces, scale, budget)` owns that storage
against a caller's shared budget; `new` lazily creates a private bounded
budget. A refused cache growth disables further allocation attempts for
that metrics instance; measuring continues with the same uncached answer.
Cloning a metrics shares font bytes and the cache's budget identity, with
an empty cache of its own. Font ownership and raster atlas allocations
remain separate from this cache guarantee. Advances are summed in `UNIT`s and each glyph's pen
rounded, so a line's width does not drift with its length. Without
proportional faces `Metrics` answers the cell: every scalar one
`CELL_WIDTH` at the scale, the line one `CELL_HEIGHT` with
`CELL_BASELINE` its baseline. So a prose consumer lays out through one
interface and its oracles stay on the bitmap face, as a cell consumer's
do.

The toolkit lends its font cache to `td_draw::prose::wrap` and re-exports
its line and hit-test types. `prose::wrap` takes an explicit `td_alloc::Budget` and lays `Run`s (text, a `GlyphStyle` whose family and font
style it is measured in, and a caller's tag, such as a link's index)
into `Line`s no wider than a width in pixels. It breaks after a space,
and inside a word only when the word alone is wider than the line; a
line holds at least one glyph however narrow. A line's trailing spaces
take no width and are dropped with the break, and a line never ends
holding only spaces: when everything before a word that moves to the
next line is spaces, leading ones included, they go with the break
rather than leave an empty line. Spaces that fit stay, as indentation.
A newline ends a line, so
empty text is one empty line and a trailing newline one more. A tab is
a space and another control the replacement character, as `text_run`
draws one. Each line keeps its width, its glyphs (`Placed`: a scalar and
its pen in pixels from the line's left) and its `Piece`s, one per run on
the line in order, with the run's index, tag and style, the bytes of its
text the line shows, and its extent in pixels; `Line::hit` finds the
piece under a pixel, so a consumer hit-tests a link by pixel.
`draw`, re-exported from `td_draw::prose`,
streams a line's glyphs at an origin inside its bounds, clipped to the
damage, up to the first whose pen is `OVERHANG` (one em of the prose
size at the largest scale, 64 pixels), or the em of the line's largest
named size where that is more (see "Sizes"), or more past the clip's
right: Noto's italic `f` and
`j` hang their ink left of their pens, so a glyph just past the clip
may still ink inside it, and a repaint of part of a line equals the
whole line's inside its damage. The raster clips the rest. On the cell
a line's draw stream
is exactly `text_run`'s of its text. Wrapping is bounded by its input: a
consumer caps what it hands over, as td-web caps its rendering.
`wrap_at_most` is `wrap`'s first lines up to a count, and stops laying
out once it has them, so a consumer keeping a bounded number of lines
pays for no more however narrow the width or long the text. Both wrapping
functions return `Result<BudgetVec<Line>, BudgetError>`: temporary pending
glyphs, the result array, pieces and placed glyphs own admission, including
replacement overlap, and refusal drops partial output. Word breaks reuse
the pending buffer. Line arrays use `Items<T>`, optional budget-owned
storage: default is an allocation-free empty value that cannot grow; a
funded instance retains its original budget. Its fallible exact reservation
lets bounded consumers limit spare capacity. Slice access cannot grow it;
`try_clone_with` delegates element copying to a fallible callback whose
own allocation behavior remains the caller's responsibility. `Line::try_clone`
uses only nonallocating element copies. Moving a line or consuming the
outer result retains the respective backing charges until their owners
drop. The cache, Items and wrapping modules have strict allocation-source
guards; font construction elsewhere in prose remains inventoried debt.
The pages of other sizes (see "Sizes") are a fixed array under the
strict guard that allocates nothing itself: each place's atlas page is
admitted once and every face made in that place after covers into it,
sharing one scratch, so the pages stay within `ATLAS`. If admission
fails the current and later lookups reuse only existing pages until
the scale changes, falling back if none exist. Font parsing and map insertion remain
inventoried debt.

The default size is `SIZE`, 16 pixels per em at scale 1, the device size
the scale times that; its line is 22 pixels with the baseline at 17.

### Sizes

A prose glyph names its size in its style: `GlyphStyle::size`, a
`prose::Size`, `Size::DEFAULT` unless a consumer sets another with
`with_size`. The default is the prose size, `SIZE` at the surface's
scale, so a draw stream that names no size is unchanged. Another size
is a whole number of device pixels per em, which does not move with
the scale. `Size::new` refuses one outside `MIN_SIZE` and `MAX_SIZE` as
`sfnt::Error::Limit("prose size")`; `Size::clamped` brings one inside
them, as td-web does with a computed size times the scale, rounded. A
size is one byte, so a style naming one is no larger than before.

The bound is 6 to 192 device pixels per em. The least is the outline
face's least (`face::MIN_PIXELS_PER_EM`), where a Latin x-height is
three pixels. The greatest is a 64-pixel heading at scale three, or a
96-pixel one at scale two. A page is 1 MiB at every size, so what the
bound limits is how many glyphs a page holds. Measured on the pinned
Noto Sans Regular and Noto Serif Bold, a page holds:

- more than 1177 glyphs at 32 pixels per em;
- 413 and 330 at 64;
- 101 and 107 at 128;
- 58 and 44 at 192;
- 32 and 28 at 256.

At the greatest size a page holds most of a Latin alphabet's 52
letters, not all of them in Serif Bold; a heading that needs more resets
its page as it draws, which costs time, not correctness. Covering the 52
letters takes 1.8 to 2.2 ms at 192 and 0.2 ms at 16. `Faces::new` and
both monospace setters refuse a family that does not size at
`MIN_SIZE` and `MAX_SIZE`, beside the prose size at scales one and four.

`Metrics` measures at a size with `advance_at`, `width_at` and
`line_at`; `advance`, `width` and `line` are those at `Size::DEFAULT`.
A family's advance is its units at the size's pixels per em, unhinted
and rounded to a `UNIT`. The prose size uses the same arithmetic, so the
prose size named (`Size::new` of `SIZE` times the scale) measures as the
default does. Which face draws a scalar does not depend on the size, so
the cache holds a scalar's source, the style whose font measured it, its
advance in that font's units and its advance at the prose size, eight
bytes, and each other size scales the units. The monospace face's one
advance scales the same way. No size is grid-fitted. Measured over the
pinned faces at scale two, `wrap` at the default size costs 13.9 to
14.5 ns a scalar over twelve runs in three families, as before sizes
(14.6 to 14.7), and up to about 5% more over Sans alone (13.9 to 14.5
against 13.2 to 13.7 ns, and 18.7 to 18.8 against 17.7 to 18.2 in
another measurement); `width` costs 30% less than before.

The bitmap face draws prose at a whole scale for the size
(`bitmap_scale`): its 16-pixel em nearest the size and at least one, so
1 up to 23 pixels per em and 12 at 192. Its advance is `CELL_WIDTH` at
that scale, and its `CELL_BASELINE` at that scale sits on the line's
baseline. At the prose size that scale is the surface's, as before. The
line box at a size follows the prose size's rule at that size. Without
proportional faces a size changes nothing: every glyph is the cell's at
the surface's scale, so in-process tests and `driven`'s read-back stay
on the grid.

An outline whose mask at a size would pass `coverage::MAX_MASK_AXIS` is
covered at the largest scale at which it fits, about its pen
(`face`'s cover, see "The atlas executor"), not refused, so a scalar the
family maps is drawn from the family at every size, as `Metrics`
measures it. Scaled about the pen, its ink stays inside what its
outline spans at full scale: inside its advance where the outline is,
and inside `reach_at`. Noto's U+2E3B, three ems, is 545 pixels at 192
and drawn 511 wide inside that advance, from one Sans page. A glyph
whose outline its font refuses at every size falls back as "Glyph
semantics" says, at the advance measured.

**Placing glyphs.** `wrap` measures each run at its style's size, so a
line may mix sizes, and its pieces keep the size in their style. A line
keeps no height. `draw` gives every glyph of a line the line's top as
its line box's top, so glyphs of several sizes are top-aligned; a
consumer aligning them on one baseline places each piece itself at
`Metrics::top_at(size, baseline)`, the top whose glyphs' baseline falls
there. `draw` streams a line's glyphs past the clip by `OVERHANG` or by
the em of its largest named size, whichever is more;
`prose::overhang(size, scale)` is one em at a size. Ink also passes the
line box vertically: a face's glyphs reach as far as its `head` says,
and the bitmap face's cell rises above a line shorter than it.
`Metrics::reach_at` says how far, above and below, at a size: every
face's reach as its `head` states it at the size, a pixel more for
coverage's rounding, and the bitmap cell at its scale for the size.
Over the pinned faces it is 8 above and 2 below at 6 pixels per em (the
bitmap cell), 2 and 3 at 16, and 12 and 21 at 192. A consumer culling
lines by their boxes widens them by it.

**Pages.** A raster draws a prose glyph at its size. At its scale's
prose size it draws from the faces sized for that scale, the path the
default always took. At any other size it draws from a face of that
size on the prose faces' pages of other sizes. Each page is one family
(Sans, Serif or Mono) at one size: a face in its four styles with its
own 1 MiB atlas page, holding at most `PAGE_KEYS` (1024) keys before it
resets. There are at most `PAGES` (8), in a fixed array, and they cover
their glyphs in one shared `face::Scratch`. A size no page holds takes
a spare atlas first, then an empty place, else the least recently used page. The
new face covers into that place's atlas storage (`Face::sized_in`,
`Face::into_atlas`), so after the first eight no page is allocated
again however the pages turn over. The page let go is made again when
its size is next drawn, and its glyphs are covered again as they are
asked for. A page remade draws exactly as one made fresh, since a face's
glyphs depend only on its bytes and size. A frame that needs more pages
than the cap still draws every glyph correctly, remaking pages as it
goes. The pages are dropped with the scale's faces when the scale
changes, before the new scale's are made. `Faces::pages_held`,
`Faces::pages_made` and `Faces::page_keys` report the pages held and
made and the keys they reset at.

`ATLAS` is what the pages hold at most, 13.5 MB (12.9 MiB): eight
pages of 1 MiB each with a key map of at most 1024 keys (at most 258
nodes of at most 768 bytes) and its shelves (48 KiB), and the shared
scratch (3 MiB: a 514 by 512 accumulator, a 512-square mask and an
outline at its point, contour and flag bounds, each at most twice that
in capacity). The scale's own faces are not in it. Measured, drawing
every glyph of the three families in four styles at 6, 7, 191 and 192
pixels per em, twelve pages through eight places, raised resident
memory by 7.1 MiB at its peak, against 11.0 MiB with a face's own
scratch and fresh page per place.

Tests pin which pages are held, made and let go, and the keys a page
resets at. The memory the bound counts on is verified by measurement,
not pinned by a test, since td-ui has no counting allocator: that the
pages share one scratch, that a new face covers into the storage of the
page it replaces, and that `Faces::at` drops the old scale's faces
before it makes the new ones.

**Switching.** A page made costs the parse of its four styles and the
covering of each glyph again; its storage is reused. Measured in a
release build at scale two, a 900-glyph frame cycling glyph by glyph
through more family and size pairs than there are pages remakes a page
at every glyph: about 4 µs a glyph at 20 to 36 pixels per em (3.6 ms a
frame), 15 µs at 48 to 128 (13 ms) and 42 to 47 µs at 184 to 192 (38
ms), where up to eight pairs the frame takes 0.4 ms. So a consumer
orders its draws by family and size, or bounds the glyphs a frame may
draw with 47 µs a glyph in mind; the order within a frame, not the
number of sizes, decides what is remade.

Measuring and drawing agree across threads. td-web's render thread
measures shared `FontData` with `Metrics::from_data_in`. The window
thread draws with its raster faces. Both depend only on the same
bytes, size and scale. The advance is integer arithmetic on the font's
units, and the drawn face is covered from the same outlines at the same
size. So faces made apart measure and draw identically at every size;
a test holds two independently made `Faces` to that.

### Page faces

A document may bring fonts of its own: td-web's pages do, from their
`@font-face` rules (td-css/DESIGN.md, "Font faces"). td-font holds and
measures them (td-font/DESIGN.md, "Page fonts"): `prose::PageFaces`,
re-exported here, up to `MAX_PAGE_FACES` (16) of them by place, each
one style of TrueType outlines, their bytes an `sfnt::FaceBytes`
(`face::FaceBytes` here) a caller may hold in storage charged to its
budget; a glyph names one by its place, `TextFamily::Page(n)`, and
`Metrics` measures it where it maps the scalar (`Source::Page`), as
Sans elsewhere. A `Face` holds `FaceBytes`, so a page font's charge
lasts until the last face drawn from it drops. `Face::page_in` takes
that owner directly. The pinned-font constructors take shared bytes
(`Arc<[u8]>`) or owned vectors.

`Raster::set_page` (for the faces at the raster's scale) and td-font's
`Metrics::set_page` (on the metrics a td-ui `Metrics` wraps, reached
through its `BorrowMut`, or on those td-page's measure holds) take a
page's fonts in place of those given before, unless they are the very
same (`PageFaces::same`, by their bytes' identity). The metrics then
forget what they measured, and the faces
let go of every page of other sizes drawn from a page font: its face,
and with it the font's bytes, goes, so a page left holds none of its
fonts in a window's long-lived faces once a raster is given other
fonts or none; its atlas storage stays, spare, the next place taken,
so no page is allocated again and none of an old font's glyphs is
drawn for a new one. A raster without prose faces ignores them. Page
fonts reach a raster's faces through `Raster::set_page` alone, not
td-font's `Metrics::set_page` on the metrics it lends.

A raster draws `Source::Page` from the pages of other sizes at every
size, the prose size too, one page a font and size, the font covered
from the pen by `Face::page_in` on its `Cell::page`: one style, so a
bold or italic glyph is drawn in it upright and regular, and a cell
that a font with neither `0` nor `M` (an icon font) lacks is half an
em wide, its empty line box an em high, neither laid on. A font whose
cell at a size passes `MAX_CELL_AXIS` is refused there before a page is
taken for it, so it evicts no page and gives up no atlas; its glyphs
there draw from the bitmap face, as a refused outline's do. A
`Page(n)` glyph the font does not map is drawn as Sans draws it.
Without proportional faces (the cell) a page font is the cell's, as
every prose family is.

`tests/prose.rs` holds a page font measured and drawn from where it maps
a scalar, at the prose size and another, Sans's advance and pixels
where it does not or no font is at the place, the cell's without faces,
an icon font of no `0` or `M` drawn, its bytes charged to a budget and
returned with the last owner, new fonts replacing the old in what is
measured and drawn at both sizes as fresh faces draw them, a tall font
widening the reach, fonts replaced by none letting their bytes go from
the faces, their pages' storage reused, a font refusing a size taking
no page with every place held, and the refusals.

### Not yet

Kerning (`GPOS` pair adjustment), ligatures and shaping, bidirectional
text, mark positioning (a combining mark draws at the pen with its own
advance, zero in these faces), hyphenation, and faces beyond Latin,
Greek and Cyrillic (Noto's CJK faces are CFF collections, which `sfnt`
refuses by name). A scalar outside the families' coverage still draws:
from the monospace face, its stand-in or Unifont. The seam reads prose
back a scalar a cell, line by line ("The semantic seam"): its columns
no longer line up with the pixels it stands at, a consumer that needs
exact geometry says it through its own verbs, and one that draws no
glyph for a space reads its words together; the message list's `shown`
read-back gives its rows' text whatever face draws it.

## Independently landable increments

The task-manager widget sequence is tracked in
[td-taskmgr's delivery plan](../td-taskmgr/DESIGN.md#validation-and-delivery):
menus, confirmations and resource tabs, followed by charts, a split pane
and a tree table, each with shared-widget oracles and existing consumer
regressions. Those increments extend the original sequence below.

1. Rule and crate: the lock guard admits sibling roster dependencies; the
   crate exists with the input layer, the shared codecs and the cell
   constants. Landed.
2. Raster: `Rect`, `Scale`, `Weight`, `GlyphStyle`, `Primitive`, `Draw`,
   `Surface`, `Composition`, `Raster`, the scrollbar geometry, the text-run
   painter, the palette and the font-licence strings. td-editor's
   `Geometry` and `Scene` compose them and `--preview` stays
   byte-identical. Landed.
3. Transport, in two landings. (a) `sys` (sendmsg, recvmsg, the pinned
   fcntl request) with `unsafe/td-ui.md`, and `wayland` with the endpoint,
   connect, `Connection`, pool files, the pointer image and `peer::drain`;
   td-editor's window drives the connection from its own loop and its
   transport tests moved. Landed. (b) `client::Client` with the object
   table, registry, SHM buffers, frame callback, pointer image and the
   turn loop `run` behind the `App` trait, a consumer's own objects held
   in the table under its `Tag`; td-editor is the first `App`, its nine
   presentation tests moved, and the probe consumer in `tests/client.rs`
   drives the client. Landed.
4. Devices, in two landings. (a) The seat, keyboard and pointer inside the
   client: bound and created there, the keymap right consumed there, the
   keyboard's state owned there and its events delivered typed with their
   serials; td-editor acts on the outcomes and keeps its gestures. Landed.
   (b) The clipboard's data-device lifecycle: manager, device, offers with
   their budgets and retirement barriers, and sources, delivered typed;
   td-editor keeps its transfers. Landed.
5. Widgets. (a) The chrome bands td-editor already draws, as `chrome`:
   the menu bar and its panel, the wrapped text block, the tab strip
   and the status row, each with a draw-stream oracle and the status
   band rasterized whole to pixels; td-editor's `Geometry` and `Scene`
   delegate and `--preview` stays byte-identical. Landed. (b) The new
   widgets a scene did not draw, in two landings. (i) `List`, the
   panel's row painter over a scrolling, selectable window with a
   scrollbar and an optional right-aligned column, for the file chooser
   and choice lists, with a draw-stream and a pixel oracle. Landed.
   (ii) `TextEntry`, the single-line field with a caret, selection,
   placeholder, right-scrolling window and a masked mode a consumer
   applies under its own trust rules, for the second and third
   consumers, with a draw-stream and a pixel oracle. Landed.
6. `td-setup`: the installer front end's first page as the second
   consumer, in two landings. (a) The crate, and its `welcome` page built
   from the raster and the chrome bands: a chrome ground, a heading over a
   hairline rule, the wrapped disclosure prose in a `Block` and a `Status`
   footer, disclosing that storage is unencrypted and the account signs in
   automatically with no password or PIN field, per
   td-install/INSTALLER.md; the prose is word-wrapped in the crate, with
   draw-stream and pixel oracles and no live compositor. Landed. (b) The
   Wayland turn loop making it a live `App`. A minimal copy of td-editor's
   native compositor harness launches the client against the real headless
   compositor, reads the tile it is placed in and asserts the captured
   pixels equal the crate's own `preview` of that surface. Landed.
7. td-portal: the file chooser on td-ui, its private handshake and second
   rasterizer deleted, and its recipe converted to stage sibling trees.
   (a) The recipe becomes a generic `Recipe::rust` cargo build that stages
   td-portal beside the sibling trees its `#[path]` modules name — td-secret,
   td-busd, td-compositor, and (through td-secret's sha256) engine — the same
   shape td-net uses, so (c) can add the toolkit by naming one more tree. The
   static-shape and selftest proofs the hand-rolled recipe ran inline move to
   a td-portal-test companion, the split td-ui-test makes for the compositor.
   Landed. (b) The second private Wayland client — the boot channel probe —
   and its `TD-PORTAL-CHANNEL-READY` marker, boot-evidence service unit and
   boot assertion retired; the private registry it pinned moves to the
   surviving dialog. Landed. (c) The file chooser's render on td-ui's raster
   and chrome bands — a `Composition` with a chrome ground, the title over a
   hairline rule, the guest path and selection-status lines, the filter as a
   `TextEntry` and the entries as a `List`, on the shared light palette — its
   own second rasterizer and font mount deleted and its render oracles regolded
   from a byte fingerprint to named palette colours. Landed. (d) Its transport
   a td-ui `App`, the private dialog client deleted, under the native
   compositor harness.
8. Driving, in two landings. (a) The transport lifted from td-editor:
   `control` (frame, envelope, codecs, response lines, `Parse`),
   `control_socket` moved intact, `control_worker` generic over the
   consumer's request type, and `replay::run`; td-editor cut over
   atomically and wire-compatibly, its framing, socket and worker tests
   and their confinement pins moved, its own `Refusal` and worker types
   specialisations of the toolkit's. Landed. (b) The semantic seam under
   "Driving": `driven` with the input event, outcome, `Controller`
   trait, action table and generic verbs, `text` read back from a
   `Composition`'s draw stream and one XRGB-to-PPM writer, proven with a
   toy controller in the crate's tests. Landed; td-photo consumes it
   next.
9. Directory finder, in two landings. (a) `finder`, the shared directory
   finder over a consumer-supplied listing (see "Shared directory
   finder"), with its oracles; td-photo's roll chooser is its first
   consumer. Landed. (b) td-portal's file chooser over `finder`: its
   filesystem model stays (descriptors, no-follow, the bounds and the
   guest-path mapping) and hands the widget a `Listing` per folder, its
   own filter, selection, scroll window and `ChooserView` deleted, the
   multi-select mark added to the widget's `Entry` for the multiple-file
   mode, and its render oracles regolded over the widget's bands. Landed.
10. Button strip: `chrome::Buttons`, a row of bezelled `Button`s on one
    band (see "Shared action button"), the button's text centred in its
    height; td-photo's mode and filter strips are its first consumer.
    Landed; the strip wrapping to more rows on a narrow band, with a
    left and width of its own, landed after (td-photo's develop and
    history bands are consumers too).
11. The cell screen: `screen`, a styled grid as a `Composition` with a
    key vocabulary and chord translation, and `screen_app`, the window
    that presented it and polled a `Handler`, proven with a recording
    handler against a scripted peer. Landed; td-news and td-mail drew
    in it, each landed in its own increment with its recipe, package
    and unit; both moved off it in
    increment 12 and it is deleted in increment 13.
12. The widget window under "Widget window": `window`, the same loop
    without the grid, whose handler paints into a raster over the
    surface and reads chords, button phases and wheel travel in surface
    pixels, proven with a recording handler against the scripted peer.
    td-news has moved onto it with the toolkit's `List` and td-editor's
    document pane (`applications/updates.md#td-mail-and-td-news`), and
    td-mail likewise, reading a message in the pane; td-mail's composing
    increment follows.
13. The cell screen deleted: `screen`, `screen_app` and their two test
    files are gone, with their public surface, their "Cell screen"
    section and their oracles here; the widget window's section stands
    on its own. Landed.
14. Slider: `chrome::Slider`, a knob on a track over `steps + 1`
    positions with the pointer-to-position inverse (see "Shared
    slider"); td-photo's exposure control is its first consumer. Landed.
15. Shortcut hints: the hint face (`hint`), the `Mark` primitive and
    `hint_run`, `Button::emit_hinted` and `Buttons::emit_hinted`, the
    held roles (`keyboard::Held`, `Keymap::held`) reported by the client
    as `KeyboardEvent::Held` and driven as `Input::Held` through the
    `held` verb; td-photo shows its chords while Alt is held. The widget
    window and the other consumers ignore the event (the task manager's
    remote answers `held` ignored). Landed.
16. The clipboard: `clipboard` with td-editor's `Outgoing` and its
    destination owner moved here, under the raw module's two pinned
    `fcntl` status commands, and a bounded `Incoming`; the widget
    window's `Clipboard` with `copy`, `paste` and `Input::Paste`, its
    serial, focus and idle-turn rules the editor's, proven against the
    scripted peer; td-editor's window on the moved writer,
    its own raw module down to two syscalls. Landed. td-mail and
    td-news copy and paste through it in their own increment
    (`applications/updates.md#td-mail-and-td-news`, "Composing in
    place").
    The primary selection, the client's second board under the same
    rules, landed after for td-term, which sets it from a selection and
    pastes it on a middle click.
17. Outline reader and coverage: `sfnt` and `coverage` under "Outline
    faces and the glyph atlas", pure, proven against fonts the tests
    encode, with pixel and closed-form area oracles. Landed.
18. The atlas executor: `atlas` with its page, shelf packing, epochs and
    dirty band; the face's `Cell` at a pixel size; and `Raster` executing
    `Glyph` through an outline face, opt-in, with the Unifont fallback
    and the explicit-background blend, under pixel oracles over encoded
    fonts. The draw stream is unchanged. Landed.
19. The face pin: a data recipe fetching the Nerd Fonts v3.5.1
    `JetBrainsMono.tar.xz` by URL and SHA-256, extracting the four Mono
    styles and the notices into an output the image carries read-only at
    `/etc/fonts/jetbrains-mono-nerd`, with a copy in `static-runtime`
    for jailed programs, and the AGENTS.md amendment naming pinned
    upstream data. Landed.
20. The grid fit: `Face::fit`, `typeface` and `pinned_face` under "The
    grid fit", and the widget window's typeface, which td-news and
    td-mail load at startup, falling back to Unifont with a note. Every
    oracle stays on the bitmap face. Landed.
21. The other consumers on the grid fit: td-editor's window, td-setup,
    the file chooser, td-photo and the task manager load the pinned face
    for their live windows, and their `--font-license` output names
    where its notices are. Landed.
22. td-term on the outline face: its cell painter draws through a face
    fitted to its grid in four styles, with the attribute mapping above.
    Its PPM oracles stay on the bitmap face. Landed.
23. td-term on td-ui: td-term its own crate and static binary over the
    toolkit, out of the compositor multicall: the VT model and its
    corpus, the renderer and its goldens, the terminfo compiler, and the
    PTY with its four ioctl requests (now td-pty's, `unsafe/td-pty.md`)
    moved here;
    `vt_keys`, the chord encoder, and the client's `activated`,
    `presented` and `focus_serial` accessors newly built; `reportable`
    and `proc_status` mounted; td-term's window, session policy and
    readiness socket in its own crate, which forbids `unsafe`; the
    `td-term`, `td-term-terminfo` and `td-term-test` recipes. Landed.
24. The host face: `face_file`'s bounded search of the user's and the
    host's font directories after the image's, used by every consumer
    and td-term; `td-builder install-fonts` and its `./install-fonts`
    entry, installing the font recipe's files from its verified pins
    under the XDG data home; and the Unifont note naming it. Landed.
25. Runtime cells: `Cell` replaces the constants in layout, hit testing
    and painting, so a face is drawn at a size the grid does not fix.
    The editor core goes first, since the other consumers lay out over
    its pane; td-term already derives its cell this way when given a
    font size.
26. Client rendering through the shared DMA-BUF presentation path,
    with GPU pixels checked against the CPU raster's oracles.
27. The editor core: td-editor's text bounds, model, fill planner, key
    profiles, layout, clipboard capture, dialog permits, controller and
    scene moved here as `editor` and the `editor_*` modules, with their
    refusals as `editor_error` and their tests; td-mail and td-news
    embed the pane through the toolkit alone and drop td-editor, which
    keeps its window, file session, control socket, replay, spelling,
    prompts and preview. Landed.
28. The vault-document policy: `Event::Fillable` and `Event::Clear`,
    `Snapshot::capture_selection`, and find's history moved from
    td-editor as `editor_search`, with their tests in
    `tests/editor_policy.rs`; the codec's line-ending policy written
    down. td-pass's notebook pane is their first user. Landed.
29. The entry and list controllers: `entry_model` and `list_model`, the
    editing and selection state over the `TextEntry` and `List`
    painters, for td-pass's search field and title list first. The
    hand-rolled entries and lists in td-taskmgr, td-setup, td-mail,
    td-news, `finder` and `confirmations` may adopt them, each in its
    own landing. Landed.
30. td-review on the widget window: the integrator's tool paints its
    panes as styled rows through `text_run` and reads the window's
    chords, its state machine on a worker thread with frame-stamped
    inputs, its terminal layer and pager deleted. Landed.
31. td-review's review in the document pane: the preview a frame hands
    the window whole, shown read-only in `editor::Controller::pane`
    with `Scene::inks` colouring its diff lines, scrolled by the reading
    keys and the wheel, selected by drag, word and line, and copied on
    `C-c` through the window's clipboard. Landed.
32. The message list: `messages` under "Shared message list", a chat
    transcript with collapsing, scrolling, selection across messages
    and whole-message and tool-result copy through the window's
    clipboard, with its oracles; td-agent's transcript is its first
    consumer, in that program's own increment.
33. Themes: `theme`'s six palettes over the shared palette's roles,
    `Raster::with_theme`, the widget window's `F12` and the per-program
    file `theme_file` keeps, with td-review's status inks moved into the
    palette. Landed.
34. Themes in the programs with their own windows: `theme_file::Kept`,
    held by the widget window and by td-editor, td-setup, td-photo and
    the task manager, each painting its live window in its theme and
    moving it on `F12`; td-term and the portal's chooser stay in `SAND`.
    Landed.
35. The key list: `keys`, shown by the widget window on `F1` over the
    frame with the handler's sections and the window's own, scrolled and
    closed by its own keys, and opened by a handler's help key through
    `take_show_keys`. Landed.
36. The key list in the programs with their own windows:
    `keys::Overlay`, the list's state, sections and laid-out lines,
    held by the widget window, and the rules a window routes to it by.
37. One spelling and style for the key list, and the list from the
    pointer: `keys::check` and `check_style` over the keymap's own key
    names and the fixed words, descriptions shown as sentences, a left
    press closing the open list (`Overlay::press` and the widget
    window), and the `BUTTON` and `ITEM` labels. Each program's rows,
    check tests and pointer entry follow in its own landing.
38. Noto's faces as pinned data ("Proportional faces"): the `noto-fonts`
    recipe and its nine pins and watches, the image's `/etc/fonts/noto`
    link, `static-runtime`'s copy, `./install-fonts`' plan of several
    faces, and `face_file`'s families, with the AGENTS.md amendment
    naming the class's new member. No program draws them yet. Landed.
39. Prose: `GlyphStyle`'s family and the prose glyph semantics, a
    raster's set of faces, `prose::Metrics` and `prose::wrap`, and the
    loader of the prose faces, with oracles on the bitmap face and on
    the pinned faces read from a checkout's install. td-web is the first
    consumer, in its own increment. Landed.
40. Prose at a size ("Sizes"): `prose::Size` in `GlyphStyle`, its bound
    (`MIN_SIZE`, `MAX_SIZE`), `Metrics` at a size, `overhang` an em at
    each size, `reach_at` and `top_at` for placing lines and glyphs of
    several sizes, an outline past the mask axis covered smaller, and
    at most `PAGES` pages of other sizes within `ATLAS`, a new size
    reusing the eldest's storage and one shared scratch, for td-web's
    styled pages (td-web/DESIGN.md §10, increment 6). The prose size
    draws and measures as before. Landed.
41. Prose in the message list ("Shared message list", "Styled
    sections"): `Controller::set_prose` and `proportional`, a styled
    section's rows `Kind::Styled`, a prose line tall, wrapped by
    measured advances (`wrap_by`), and one measuring walk for painting,
    hits, tooltips and laid widths; code and `Look::MONO` in `Mono`,
    prefixes in `Mono` a cell a character; without faces the cell
    model exactly.
    td-agent's transcript is its first consumer (td-agent/DESIGN.md §4,
    Markdown). Landed.
42. Sizes in the message list ("Styled sections"): `Look::LARGE` and
    `Look::LARGER`, a styled row's size class its largest text's, its
    height and baseline that size's line, a smaller glyph on the row's
    baseline (`top_at`), measured by `advance_at`; plain on the cell.
    td-agent's top two heading levels are its first consumer. Landed.

Allocation helpers use the sibling `td-alloc` implementation under its
reservation and error contract (`td-alloc/DESIGN.md`).
