# td-page

**Status: normative for the crate's boundary; the behaviour it makes is
td-web/DESIGN.md's (§1 below names the sections).** td-page is td-web's
page engine, taken out of the td-web binary so a second program can
show a styled page: td-mail's HTML mail is the second (§4).

Replaced controls use td-ui palette keys for normal and dual CSS color
schemes. A single inherited light or dark scheme fixes the control face,
frame, placeholder and text colours. Focus and selection follow td-ui.

## Bidirectional prose

Tree construction records inherited HTML `dir` alongside disclosure
bits. The default is ltr. For `auto` and implicit `bdi`, take the first
strong direction outside Unicode isolates in each laid source fragment.
Each such fragment resolves its own embedding, override and isolate
controls up to explicit level 125. The class table comes from
td-unicode. Resolve marks, numbers, separators and neutrals in their
isolating runs. Match common paired brackets with a stack of 63.
Reverse ranges of indices from the highest level down to one. This
preserves digit order inside right-to-left runs.

One preliminary replay measures advances into fixed stack buffers
bounded by td-layout's MAX_FRAGMENT_SCALARS. The normal replay visits
source places in logical order with those visual positions. CSS case
expansions use one source range and separate glyph advances. Hit tests
and caret motion treat their combined extent as one source unit. Paint,
hit halves and caret positions agree. Copy and find keep source scalars. Page
descriptions reflect CSS case conversion in DOM order. Only painted
glyphs mirror common brackets
and use contextual Arabic presentation forms. Nonspacing marks allow
joining, as do tatweel and ZWJ. ZWNJ interrupts it. A page font that
lacks the presentation glyph keeps the original scalar. Layout uses
the advances after CSS case conversion and before presentation shaping.

This is fragment-local. There is no reordering across markup, collapsed
space fragments or wrap boundaries, CSS direction override, general
OpenType shaping, ligature substitution or complete Unicode mirror map.

## 1. What it is

A page made, laid out and painted, and the places over it:

- `tree`, `charset`, `gather`, `sheets`: td-html's tree under the page's
  tree term, document text transcoded under the caller's reservation policy,
  a page's style sheets gathered from its `style` elements
  and `<link rel=stylesheet>`s and decoded, and compiled with td-css's
  user-agent sheet and td-page's own (`page.css`) for an environment;
- `controls`: a form control's state as its markup gives it, its
  intrinsic size and how it is painted (td-web/DESIGN.md §10, "Form
  controls");
- `validity`: a form's constraints checked before it is sent, the
  first control in tree order that does not satisfy them and why
  (td-web/DESIGN.md "Form controls"); reading only, the focusing and
  the refusal td-web's;
- `pipeline`, `page`, `fonts`: parsed, cascaded and laid out by
  td-layout over td-font’s validated font data, using the same CSS font
  adapter for measurement and paint. `Laid::new` takes `fonts`'
  `Measure` over td-font metrics: it wraps td-layout's measure and
  chooses a page's own font for each scalar itself, so geometry, glyph
  ink bounds and the layout's advances all come through it. The
  painter draws with the same measure. Supplying UI metrics transfers
  their font data and cache together to the page. The pipeline takes
  that measure through parsing, refusal fallbacks, text fitting and
  relayout for a new viewport, scale, zoom, face, colour scheme or styles;
- `faces`: a page's own fonts, matched to a computed style and a
  scalar, measured and painted in, and those its text wants
  (td-web/DESIGN.md, "Web fonts");
- `inline`, `memory`: the inline picture types from td-picture over td-pixels, each at the density
  its `Set` gives it (`Shown::at`: a `srcset` candidate's in the
  layout's environment, else the picture's own, an entry no larger
  than it was without one), and the terms a page is made in;
- `sources`: an `img`'s `srcset`, or its `picture`'s `source`s',
  parsed and one candidate chosen for an environment and a caller's
  type filter, every candidate written taken whatever its URL names (a
  format is known by its `type` or its body, never its path), a
  picture's children walked once for its `img`s in tree
  order (`tree::SourceWalk`), and a chosen candidate's density in
  another environment (`density_in`); `reselect` chooses again, or is
  `Short` where td-css was refused memory for a `media` or `sizes`,
  so a caller keeps the choice it has; `select_below` chooses under a
  candidate the caller's bounds refused, by density, in its holder's
  set only, an `img`'s set falling to its `src` unless the `src` names
  one of its candidates, and a `source`'s to nothing;
  parsing and choosing only;
- `backdrop`: a layout's background pictures by URL laid as tiles, each
  layer sized, placed and repeated over its box and fitted once to its
  tile's size with the layout, the canvas's box's positioned in the
  root's (`canvas_source`, by computed values) and painted over the
  pane (td-web/DESIGN.md §10, "Painting", "Background pictures");
  `Laid::background_urls` gives the URLs a layout's boxes name, a
  value boxes share once while it recurs, with the base each is
  joined against (`sheets::SheetBase`: the document's, or a gathered
  sheet's, `Sheets::answered`), for the caller to fetch;
- `view` and `paint` share td-layout's scrolled frame and clipping geometry.
  `paint`, with `stack`, emits td-draw commands under its paint budget
  for a td-ui raster, in paint layers by stacking (`Laid::layer_count`,
  `layer_boxes`, `layer_lines`, `layer_markers`, `layer_at`);
- `vector`: a td-svg drawing painted into a picture at a device size,
  bounded (§5); `tree`'s `Tree::svg_markup` appends an inline drawing's
  markup for td-svg to read (§6);
- `text`, `search`, `view`: places, text, find through td-layout’s
  streaming matcher, selection, links and
  scrolling over a layout; a view taking controls (`View::controls`)
  rings a layout's links and the form controls a person can use
  together (`Laid::focusables`; a control disabled or not shown is
  not one, and a block-level one is pointed at by its border box
  within its clip, the last painted winning, through the box spans,
  `Laid::control_box_at`, none of `pointer-events: none` or under a
  box of a higher layer painting a ground there, a fixed one's met
  where it is drawn, and shown by it, `Laid::control_box`), one
  that does not its links alone; paint draws each control as the
  caller's `controls::State` holds it, given the tree, and frames
  `Marks::focus`. A fieldset's disabling is marked per node in the
  tree's one walk (`Tree::fieldset_disabled`), so layout and paint ask
  `controls::disabled` of every control in constant time. A link's
  `href` (`Tree::href`) is a link's own: a control's is none. A text
  field's or text area's state is its typed text and, focused, its
  `Editing` (caret, selection, a password shown); paint draws the text
  in the page's font scrolled so the caret stays in the box, the
  selection's band and the caret, a text area's row by row from the
  first in sight, its lines wrapped at its box unless `wrap=off`
  (`controls::AreaRows`). `controls::Shown` measures a row for paint
  and a click alike, and `controls::field_hit`, `area_view`,
  `area_hit` and `area_step` give paint, a click and the caret's moves
  by rows one scroll and one column (`View::control_at` finds the box
  clicked and the point in it, `Laid::control_extent` the box a key
  moves in). A form's submission is
  read here, its sending td-web's: `controls::form_entries` streams
  HTML's entry list, each control as the caller's state holds it, to a
  caller's sink, each value text or a file input's file, none while
  none is chosen (`controls::Value`), the files a file input holds the
  caller's (`State::file`, which paint shows too, its first file's name
  and how many). Report both a password with a value and whether an
  entry carries a chosen file, including one of zero length;
  `controls::implicit` says how `Enter` in a field submits a form;
  `controls::owned` walks the controls a form owns and
  `controls::form_owner` gives a control's form, a `form` attribute's
  read through the tree, which finds the form each one names in its
  walk (`Tree::named`), so `State::checked` and `Control::with` take
  the tree;
  `controls::submits` which controls are submit buttons and
  `controls::press` what pressing a button does. The ring holds a
  `button` element as a control (`controls::ringed`), pointed at,
  shown and framed focused by its own box as a block-level control is,
  not by the boxes its `::before` and `::after` lay in it.

The interactive `pipeline::parse` and script snapshots mark the first direct HTML
summary child of each details element in the same index as fieldset
state. Each sibling list is scanned at most once for that purpose.
The effective open state supplies selector matching and box generation.
The page sheet adds a generated marker on those pages. A summary joins
the control ring by its box, yielding to links and controls inside it.
`Tree::toggled` shares the document and indices, charging a byte per
node for the new immutable toggle map. A different tree handle forces
a fresh cascade. Script snapshots read the live attribute and never
apply a toggle map. Passive `markup_page` callers keep their fully
expanded content.

The style set records use of hover, active, focus, focus-within,
placeholder, target and popover selectors. No page currently displays
a popover, so `:popover-open` matches nothing. Markup and scripted snapshots
project requested pointer and focus paths in one byte per node while
present. A fresh script snapshot rebuilds paths for connected nodes.
Native markup can also project the fragment target. A change of
interaction or a selector using :placeholder-shown precludes reuse
of the previous text cascade.

Only public text and search inputs can match :placeholder-shown.
Script snapshots use the public projection. On native pages,
`Tree::reconcile` records just the IDs of edited public fields whose
emptiness differs from the markup. It tests eligibility before
asking the caller about edits. No private field supplies a value or
emptiness bit to a selector.

td-web/DESIGN.md is the contract for what these do: §10's "Pipeline
and threads" (the steps; the threads are the caller's), "Memory" (a
page's terms), "Sources", "Subresources" (gathering and cascade order;
fetching is the caller's), "Places, find, selection and links", "Cuts"
and "Painting", and §5's "Encodings" for `charset`. A rule stated there
is not restated here.

### Element measurements

`pipeline::measure_layout` builds one private layout for the supplied
style choice, viewport, pictures and fonts. A refusal returns to the caller
immediately. The caller can stop before the cascade and before layout
on top of the pipeline's normal cancellation checks. A measurement
cannot trigger the browser's display fallbacks.

`pipeline::measured_page` accepts an author layout from that
measurement for display. It checks cancellation and the identity
of the supplied tree. The caller must have kept the same markup,
resource sets, sheets, view inputs and page budget and must have
projected everything needed for painting. This path computes the
same omitted and late sheet counts as a fresh author layout.

`pipeline::styled_with_pictures` also accepts a settled set of inline
images for display. A host omitting background images can
carry this set across a DOM edit if `Tree::same_images` holds. It
checks the base as it was judged, ordered node identities and all image
candidate inputs, including each picture's preceding sources. Inline SVG
requires equal node contents and links throughout the drawing.
The equality walk is iterative and the drawing roots are disjoint.
The full comparison walks the direct image children of each picture
together, comparing each preceding source once even across nested
pictures. It can decline reuse if an image moves between pictures or
a picture's list of image children changes, even for a blank image.
A consumer extending the list can bound repeated source reads with
`picture_source_prefix`. It counts the bytes of the four input values
of each preceding source once for every image that can use it.
When the set changes, a host may still keep an individual HTML image
listed in both trees under the same node ID (including its generation)
if the page policy, `same_base` and `same_image_inputs` agree. The latter
compares the image and its candidate holders independently of list order.

`Laid::client_box` reads an immutable layout in CSS pixels at a supplied
scroll position. Block geometry gives the border rectangle and padding
box dimensions. Fixed layers retain their coordinates. Inline bounds
combine the advances of text over their full line heights, replaced
fragments and decorated inline slices in the subtree. An inline-block
or an in-flow block interrupting an inline contributes its border box.
Include padding and borders, excluding margins. A replaced inline uses
its border widths to give its client dimensions. Other inline client
dimensions and absent boxes give zero.
The caller supplies a work check for each box, line, fragment and tree step
and can abandon a query without allocating.
The caller handles any special root or viewport rules.

For styled inline boxes, use td-layout's per-line rectangles for
painting, ink reach, pointing and the links list. Draw backgrounds
and straight border sides in opening order. Omit the vertical side
on a cut through a box. Preserve the inline-block border rectangles
already painted on this line. Charge each comparison when splitting
a fill around them. Honor clipping, opacity and pointer events.
Text and its decorations use each fragment's shifted baseline.
Padding in a link takes the link's action even where only the
padding of the line meets the clip. Selection still uses
the nearest original text boundaries and inserts no extra text.

### Visible prose

`paint_described` optionally reports advancing prose characters in
paint order before font batching, with their link and a point in
window pixels. Ignore generated text, form values, matching foreground
and background colours, and centres outside the clip or under higher
boxes, including those with transparent backgrounds or disabled
pointer events. Charge each layered coverage test the full box count
plus one against a separate MAX_PAINT_WORK. Exhaustion or a callback
returning false ends observation without interrupting paint and sets
`Painted::description_cut`, so a caller can decline operations that
require complete observation, such as matching a link by name. The caller
discards a description when paint is cut. This is an excerpt of the
laid text. Overlapping glyphs, custom fonts and page colours can make
it differ from the pixels.

### Paint replies

`paint::stream` encodes one paint into caller storage for a future
content process. It defines neither a channel nor a resource transfer.
The window owns each outstanding request and must retire its ticket
on receipt or cancellation. The receiver keeps the complete bytes
immutable and the resource table stable until replay returns.
It discards any refused reply. It must cap input at MAX_BYTES before
buffering. No drawing is dispatched before validation succeeds.

All integers use little-endian order. The 16-byte header holds TDP1,
a u64 ticket and u32 draw count. Each command gives a clip (four u16
values in surface pixels) and a byte tag. Fill (0) carries a u32 colour. Its clip is
its entire visible rectangle, including for deeply scrolled fills. Image (2) carries a rectangle and u64 picture id.
Rectangles have i32 origins and u32 dimensions. Glyph (1) gives an
i32 pen pair, u32 scalar and two u32 colours followed by three bytes
for flags (bold, italic and medium in bits 0 through 2), text family
and size (zero for default). Page faces start at family 4. Flag bit 3 carries the high
family bit, so every u8 face index fits in the same record length. A failed
encoder never returns a shorter valid stream from finish.

Validation checks the ticket, frame, clip containment, ink sources,
exact length, MAX_PAINT and the pane pixel budget. The caller
confirms page face slots and both the picture id and destination
rectangle. Count every picture as blended and each glyph as a full
em square even for spaces and partial damage. Use at least the
scaled default em for bitmap fallback. Cap runs of family and
device size at 256 for a reply to limit atlas rebuilds. This can decline a paint that fits the
local renderer. The stream has no window marks.

## 2. The boundary

The production library and its dependencies build without std.
td-page fetches nothing, starts no thread and holds no window. Its
caller brings:

- the markup, charged to the page's budget, and a cancel flag each step
  reads;
- the sheets a page names: `gather::Sheets` says which it wants, and the
  caller answers each `arrived` or `refused`, from wherever it likes,
  and may first mark one `foreign` (had from another site than the
  page's), a mark every sheet it imports inherits, for the caller to
  read back with `is_foreign` when it fetches them;
- the pictures: `inline::Inline` from pixels the caller decoded, and an
  `inline::Set` of them by node for a layout, with the background
  pictures by the sheet and URL text a style names each with
  (`Set::with_backdrops`, `Backdrop::new`), found by a hash of both
  (`url_key`), their text then compared, the text read held to
  `MAX_URL_WORK` a layout; td-picture is the decoding
  td's callers share, each at its own limits. `Inline::from_painted` moves
  a painted SVG's charged pixels and blank state into the page and selects
  placement by its natural dimensions or its ratio alone. A set can
  also carry sizes for pictures whose pixels have been released.
  `Laid::replaced_rects` gives their boxes in page CSS px after inner
  scrolling and marks viewport-fixed boxes. `background_urls_in`
  restricts discovery to a vertical band in those coordinates before
  suppressing duplicate styles, always including the canvas and fixed
  boxes;
- a `page::Want` (viewport, window scale, zoom, body face, styles, colour scheme, pictures) and
  `fonts::Measure` over the caller's prose metrics, given the page's
  own fonts, if any, with `set_fonts`.

It gives back a `pipeline::Page` and its `page::Laid`, which the caller
paints, searches and scrolls on whatever thread it chooses. Placing,
selecting and hit-testing over a layout (`text`, `view`) take any
`FontMetrics`; a caller passing its page measure first has it measure
with the layout's zoom and own fonts (`Measure::follow`), as a paint does
itself, so a place is found where its glyph was laid and drawn. A page's
caller passes that same zoom in `view::Pane` or `paint::Frame`.
`Want::density` combines it with the surface scale for the CSS resolution,
picture fitting, measured text and paint. A page's last drop is the
caller's to place. td-web keeps it on its render
thread. An `inline::Witnessed` rides on a page, each decoded picture and
each fitted copy, and tells a witness, when one is given, what dropped
on the thread that dropped it; none is given in production.

For a view with input for inner scroll bars, `Laid::with_box_scrolling`
builds a private view over the immutable layout, sharing its fitted
pictures. Its storage for td-layout's scroll ranges, clip chains and
paint indexes comes from the caller's budget. On refusal the caller
still has the original layout, with `auto` and `scroll` content in
full. A print or reader view can use that layout too. Copying and
searching either view walk the same complete text.

`Laid::scroll_box` moves a range in CSS pixels, rounded to whole device
pixels. The content moves within its padding edge. Its own background,
border and overlay scroll bars move with its ancestors and its own
sticky displacement. Descendants
follow the same chain of clipping boxes for painting, pointing, text
selection, client rectangles and form controls. The view excludes
points on the drawn thumbs. A run of 64 entries follows their nearest
shared scrolling ancestor. A child with a different offset contributes
the bounds of its scroll port to the run. The individual entries of
each run in sight use their own offsets and clips. Cache the combined
offset and clip at each port. Moving it updates just that subtree,
parent before child, so paint never walks ancestors to find a clip.
Each overlay thumb is indexed in its box's inner layer and drawn
after that layer's content. Omit glyph centres under a thumb from the
visible prose report. Charge each span and thumb visited.

Call `Laid::scroll_viewport` with the page's scroll in CSS pixels
before painting or pointing when the viewport moves. A sticky box
uses td-layout's inset and travel limits. Its displacement applies
to its own border and to its subtree before any internal scroll.
Resolve it against the nearest scrolling ancestor or the viewport.
A stationary overflow container (`hidden` or `auto` without travel)
keeps sticky descendants inside it. A cell, row or row group can
travel to the edge of its table. Nested sticky table parts share
that limit. Use each sticky ancestor's travel
when bounding a chunk containing several separately moving boxes.
Viewport motion updates only subtrees rooted at a sticky box outside
any scrolling box. An anchor records the line's ordinary flow position
with the inner offsets, so a stuck heading retains the page offset
across a resize. Prefer a line still in flow when choosing the top
for Find or saving a place. A displaced footer cannot count towards
reading progress. No sticky displacement is stored in history.

`scroll_from` starts with the focused node or the box under a point,
then tries each enclosing port until one moves. It returns that port's
node and pseudo-element as a `ScrollPort`. Further steps in the same
document use `scroll_port`, which resolves that identity on the current
layout and stops if the port is gone or cannot move.
The caller scrolls the page if none moves. Supply CSS pixels.
Page travel excludes descendants
of scrolling boxes. `reveal_element` brings a block's border into view.

On scripted layouts, `Laid::scroll_target` locates a block directly.
A zero-size border still gives a position. Return no rectangle for
a pinned target or an element with no layout pieces.
For inline targets the shared geometry indexes text, replaced fragments
and decorated slices by containing block and enclosing element's tree
rank. An interrupting in-flow block contributes its border to the
surrounding flow. Skip ordinary text directly in blocks. Count the
index's retained capacity in `Laid::bytes` on relayout.

Find the target's nearest ancestor with geometry and its last
descendant within the document depth bound. Two binary searches
isolate its rank interval in that flow. Only those pieces consume
visits. A target inside an interrupting block finds its own pieces
in the inner flow. Resolve motion and fixed layers in the requesting
view. This lookup moves no inner box.

Each port links to its neighbours with nonzero offsets. Saving
positions visits just those boxes. A second list holds at most one
pending scroll notification per moved port. `take_element_scroll`
drains it, skipping generated boxes. Restoring positions queues no
event. `element_scroll` looks up the element's own offsets and range
by its full node identity.

`box_positions` remembers moved boxes only. Supply it on a replacement
layout of the same document. Restore by node with its generation and
pseudo-element, clamping to the new range. For a search hit or other
text place, call `reveal_in_boxes` before moving the view to the place.
It adjusts the innermost box first. For a fragment jump,
`reveal_fragment` aligns the line in flow to its top margin in each
port. Focusing a control follows its border where it is drawn.
These operations run no scripts and require no new layout.

A caller with a live scripting-enabled HTML document can give
`Tree::from_snapshot` an immutable copy charged to the page's tree
child. The user-agent sheet hides `noscript` on these copies, even
with the page's own styles disabled. The ordinary parse keeps
`noscript` as fallback content. Node identities
and generations carry across. Tree order, links, sheets, pictures and
form ownership are rebuilt from the connected tree on each copy.
A projected shadow tree retains the document base chosen before
projection. Shadow descendants cannot supply page titles, page
sheets, form IDs or submission controls. Until scoped forms are
supported their controls have no browser form owner.

`Tree::with_canvases` takes the sizes and straight RGBA pixels of
attached HTML canvases outside foreign subtrees and other canvases.
It enables td-layout's canvas replacement.
The tree keeps dimensions by node, including for clear and zero-sized
canvases. A private measurement can omit pixels. Revision zero is
clear. Up to MAX_PICTURES nonempty bitmaps live in a separate set.
They use page storage and share an immutable premultiplied picture
across snapshots of one session when node identity, dimensions and
revision match. The layout fits both sets in one pass under the
smaller work allowance, charging canvas fits to a 16 MiB child of
the page per snapshot. Clear canvases and refused fits are transparent.
Canvases themselves never enter the image candidate list.

`pipeline::canvas_page` can refresh just the pixels of a scripted
author layout with no picture candidates and no host picture set.
The caller checks that
only canvas pixels changed in the same session and holds all host
inputs fixed. The tree shares its document and tables, the styled
document its cascade and the layout its geometry, nesting and
stacking. Each frame reads every previously attached canvas by node
identity, checks its dimensions and fits the resulting set anew under
the same limits. A missing surface, size change or refused fit rejects
the refresh. The previous frame stays immutable. A later relayout
reads the new pixels from the new tree.

`pipeline::text_layout` may reuse a scripted author layout's cascade
for a new projected tree without pictures or canvases. The host keeps
the viewport, markup, sheets and fonts fixed. Both the layout and
its cascade must match the viewport, as a height-only relayout may
retain an older cascade. Sheet sources must still match.
td-layout checks the full document for text-only changes
and lends its immutable boxes and styles to a new styled document.
The node index, decorations, sheet bases and font rules stay shared.
The old layout continues to see the old document.

For up to 64 KiB across changed text nodes, equal-length changes
in ordinary text boxes with `text-transform: none` can also keep the
geometry, stacking and line indexes. At most 4096 differing bytes are
measured across those nodes.
Each differing byte must replace one ASCII letter or digit
with another of the same class (letter for letter, digit for digit)
and equal scalar advance in that style. A digit and a letter can have
different Unicode line break rules around punctuation, even at the
same width. Thus byte offsets,
line breaking, space folding and measurement are unchanged. Vertical
ink bounds are per style. The document charge must match, to keep
the layout's page charge accurate. Other text changes rebuild layout
over the shared cascade. Selector, structure or sheet changes take
the usual pipeline.

During live measurement and display, count the displayed snapshot's
own tree, style and output charges beside a fresh cascade and layout.
After surrendering geometry, the old tree is still retained. Each
layout starts with a fresh ceiling, charging only the current overlap
independently of the preceding cascade's construction limit. Reusing the
cascade counts its charge once, and retaining geometry counts the
output once as well. A predecessor's own admission may have included
earlier layouts, so read its output charge directly. A live update
refused on both markup rungs stops before extraction.

`paint::same_text_in_frame` can rule out damage for a text-only
change sharing geometry with no public controls or focusable items.
It compares source slices for every fragment reached by paint's
vertical ink spans, including pinned layers. Fall back to repaint
above 64 layers, 65,536 lines, 4,096 visits or 65,536 bytes compared.
The caller checks marks and window state.

Positioned boxes retain their clipping ancestor index. Paint reads
the ancestor's cached f32 clip. For viewport observations
`Laid::outer_edges` instead intersects the original f64 edges along
that same chain, charging the caller for each visit.

Browser callers use `td_url::BROWSER` for document bases and each
HTTP(S) sheet address. Keep the caller's `Scratch` alive while
using a base from `Tree::base`. With no base or an invalid one the
document address applies. A storage refusal returns an error and a
script policy decision takes precedence over the markup. Address
scratch spends the page budget. Within `gather::MAX_HELD`, sheet
requests and changed redirect targets share 248 KiB. If a request or
answer does not fit, omit that sheet and count it in the tally. Its
imports must never be resolved against a substitute address.

`Sheets::for_script` collects styles and their imports for the
caller's own network checks. It omits data URLs. `Sheets::link` names
the link whose attributes say how a sheet is fetched. The caller
decides (`Scripted`) whether an inline element can import styles and
whether an `http` sheet is wanted from `https`. For successive snapshots of this same document
and the same encoding, `Sheets::same_sources` permits reuse only
with the same base as it was judged, ordered sheet identities, link references,
integrity and crossorigin attributes, inline texts and media queries.
`Sheets::preserves_sources` also accepts insertions with every earlier
input unchanged and in relative order. A scripted host may use `Sheets::continued`
on the settled collection and `append_link` for each new link.
Iteration follows the current tree order. Each private continuation shares the original strings and
budgets. Its entries keep their original indices, foreign flags,
import chains, fetch count and omissions. The caller still decides
every fetch and publishes only a settled continuation.

`Tree::from_snapshot_with_controls` also asks the caller for live values
of connected HTML inputs outside foreign subtrees. It accepts text,
search and checkbox inputs with absent autocomplete or the on or off
keyword. It copies matching `controls::Public` values under the page
budget, bounding text with `controls::field_scalars`. The table uses
tree order and lookups check the full node identity. `Tree::public`
reads this copy. `Tree::control` overlays it on the markup defaults
for paint and editing. Local `controls::State` edits take precedence
in paint. The projection leaves attributes, form submission and
validity unchanged. A caller choosing to supply live text and search
values through `controls::State` can distinguish the person's edits
from script values with `user_edit`, keeping length constraints specific
to user edits. The `from_snapshot_with_edits` and
`control_page_with_edits` variants also preserve a user-edit flag
on each public text value. `Tree::edited_text` reports that provenance
independently of the value, even for an identical script assignment.

`pipeline::control_page` refreshes a scripted author layout after
public value writes alone. The caller must keep the same document,
control membership, session and rendering inputs. A canvas, ordinary
picture candidate, host picture set or rule using :placeholder-shown
rules out this path. Only
text, search and checkbox values qualify. Their intrinsic sizes
depend on the control kind, size and font metrics. The cascade
reads markup, including checked and value attributes. None of
these inputs changes with a display value. The layout therefore
keeps its document, lookup tables, cascade, geometry, nesting and
stacking. It replaces only the sparse projection in tree order,
reading the full node identities of the previous projection and
applying the same privacy and text limits. Missing or incompatible
values, cancellation and reservation failures refuse the refresh
without changing the previous snapshot.

`View::node_at` reports the snapshot node at a window point, including
text outside a link, controls and the empty area of a block. The
caller routes that identity to its live document. `View::link_at`
continues to report just entries in the focus ring.

To come with td-web's script (td-js/DESIGN.md, "Form state", "Regular
expressions"): a control's state lives in td-html's mutable document,
and `controls::State` reads it there rather than from the caller's
own tables; and `validity` checks a `pattern` through td-ecma-regex.
td-page itself runs no script and depends on no part of td-js but that
regular-expression crate.

### Page selection

`selection::Pointer` keeps one gesture and the preceding click. The caller
supplies monotonic milliseconds, the multi-click interval (500 ms in both
windows), the pane and an optional action for a single click. A press
normally clears the selection. Moving more than four scaled pixels on either axis
starts a drag from the place nearest the press. Only a click returns the
action on release. Cancelling drops the gesture and click history.

A second press within the interval and distance selects the word under
the pointer. A third selects its paragraph, a fourth starts over. These
clicks keep their range through a drag. An extending press instead moves
the end from the existing anchor, starting at the press if there is none.
It takes no click action. Only ordinary clicks without an action count
towards a sequence.

Each box keeps its used `user-select` beside the decoration bits.
Auto follows the parent, initially text. None prevents a selection
starting there and excludes its text from copy and selection ink,
leaving search, visibility and link activation alone. A descendant
set to text can opt back in. A plain press in an all subtree selects
the outermost contiguous all range, including wrapped lines. Dragging
and keyboard extension take that range as a unit. A key keeps the
anchor when shrinking the selection and snaps in the direction of
the step. A click action still takes precedence.

The caller updates the moving end after motion and after scrolling.
Once the pointer has moved, holding a selection past the top or bottom
requests a line of scrolling plus one per whole line beyond the edge,
up to four every 50 ms. A pane shorter than a line requests none.

`View::extend_selection` starts at the focused link or the top visible
place when there is no selection. Shift with Left or Right moves by a
character, with Ctrl by a word, and Shift with Up or Down by paragraph
boundary. The caller reveals the moving end. Selecting clears link focus.
`View::select_all` uses the bounds of one layout. The caller paints the
range and offers its text to the clipboard under its own limit and budget.

## 3. Trust and build

A standalone `td-*` roster crate (AGENTS.md "Rust code") built with core and
td's own crates by path (td-alloc, td-charset, td-css, td-draw, td-font, td-html,
td-layout, td-math, td-picture, td-pixels, td-std, td-svg-paint, td-url;
td-ecma-regex to come, §2), no external dependency, and
`#![forbid(unsafe_code)]`. Its inputs are hostile: every parser it
feeds is bounded by td-web/DESIGN.md §10's limits and the crates' own.
Its storage is td-alloc's, budgeted, and its sources are guarded paths
of the allocation guard (`builder/src/allocation_guard.rs`). It is
staged beside each program that builds it; it has no recipe of its own.
Its tests read no crate its production does not: the page-font tests
encode their fonts with td-font's test encoder (td-font/DESIGN.md,
"Tests"), mounted by path, and draw through td-draw's commands.

## 4. Callers

td-web, and td-mail's message view (td-mail/README.md, "HTML mail"
and "Memory"): a page made from a message's HTML part, styles on,
every sheet and every picture it names elsewhere off, on td-mail's
page thread within a budget of its own measured against td-mail's
jail, with td-mail's head as a text page above it, its links taken in
the pane and opened outside it. `Tree::absolute_base` for messages
keeps the ordinary `td_url::MAX_URL` limit. The pictures its `cid:` URLs name
among the message's own parts are decoded through td-picture at
td-mail's limits, an SVG one painted at its natural size (td-mail
README, "HTML mail"), and laid by `pipeline::again` with an
`inline::Set`,
as td-web lays a page's. td-mail reads an `img`'s `src` alone
(`tree::Tree::src`), never calling `sources`: an `img` with only a
`srcset`, or only a `picture`'s `source`s, is in `Tree::pictures` but
lays no picture there, and a `source`'s candidates, wherever they
point, are never fetched or laid; its `src` is laid as any. It still
takes one of the tree's `MAX_PICTURES` (128) places, so that many
`srcset`-only `img`s before a `cid:` one leave it unlaid, as that many
`src`s would: only a sender degrading their own message meets it. Each
further use is its own amendment, and the one that makes a rule here
caller-neutral moves that rule from td-web/DESIGN.md to this file.

**Pages of td-web's own.** td-web alone also gives td-page markup it
writes itself, its history and bookmarks lists (td-web/DESIGN.md §6,
"Pages of td-web's own"), through `pipeline::own_markup_page`: parsed
as `tree::Source::Own` and laid on rung `Own`, with the user agent's
sheet and no other, no picture, and at most `tree::MAX_OWN_MARKUP`
(1 MiB) of markup, refused past it. It is not a path for web content:
td-web writes that markup from its own profile, escaping every text
and attribute it takes from there, and its links are absolute URLs the
caller resolves without a base.

## 5. The vector painter

`vector` paints a td-svg `Drawing` (td-svg/DESIGN.md §3) into a
picture. The page engine re-exports the no_std td-svg-paint crate as
`vector`. It maps td-svg drawings onto td-coverage fills and strokes
and composites into td-pixels buffers under the caller’s budget. td-picture's `paint_inline` calls it for a
page's SVG `img` (td-picture/DESIGN.md, "SVG pictures are painted";
below, "The caller").

```text
vector::paint(drawing, width, height, term: &Budget, work: &mut u64,
              cancel: &AtomicBool) -> Result<Resident<Fitted>, Error>
```

The picture is `width` by `height` device pixels of td-ui's `Fitted`,
premultiplied BGRA in eight bits, held as a `memory::Resident` under
`term`. `Error` is `Work`, `Edges`, `Memory`, `Size` (no pixels, past
`MAX_PICTURE_AXIS` or `MAX_PICTURE_PIXELS`, or a shape's points past
td-ui's bounds under its map), `Cancelled` or `Layers`. A
refusal is the whole picture's: nothing partly drawn is returned, and
every charge is returned with it.

**Pointer targets.** `paint_onto_with_hits` takes an optional map budget.
For inline drawings with painting operations it can return a `HitMap`
alongside the same picture, within the picture limits and the caller's
map budget. Each device pixel has a two-byte element number
(`td-svg/DESIGN.md` §5), initially zero.
The last targeting fill or stroke with a nonzero rounded coverage
factor wins, using the same clip, mask and device coordinates as the
ink, even inside a layer. A shape without a target leaves earlier
numbers untouched. Text hits follow the glyph ink. Skipped paints,
including shapes or enclosing layers whose opacity rounds to zero,
supply no targets. This is a painted subset of SVG pointer events.

The map clear costs one additional unit per pixel. Each cell reported
for a targeting paint with a map costs one more, reserved and settled
with its color. An absent budget, a size or storage refusal, or too
little work for the map clear leaves the ordinary painting path. A
failed paint returns no map and releases its storage.

**Paint.** The picture starts transparent, and the drawing's root is
mapped onto it by `Drawing::fit(width, height)`; with no fit it stays
transparent. The ops are drawn in order. A shape's map is the fit after
its own transform. A fill or stroke whose opacity (its own times the
shape's) is no level at all, below half of 1/255, is not drawn. Its fill
is td-ui's `Rasterizer::fill` under its
rule, then its stroke td-ui's `Rasterizer::stroke` with its width, join,
cap, miter limit, dashes and offset, both under that map. Each covers
only its region: the shape's bounds grown by its stroke's reach (half
the width times the miter limit, or √2, whichever is more), mapped, a
pixel more each way, within the target.

A color is straight; each channel is rounded and premultiplied by its
rounded alpha. A gradient's color is found at each covered pixel's
centre, mapped back through the shape's map, the bounding box's unit
square for `Units::ObjectBoundingBox`, and the gradient's transform,
applied in that order. A linear gradient's t is the projection onto its
vector. A radial gradient's t is the two-point cone's: the largest t
whose circle, from the focal circle at 0 to the end circle at 1,
passes through the point with a radius not negative. Where no such t
exists, as outside the cone of a focal point beyond the end circle, the
pixel is transparent. With the focal circle on the end circle's edge,
the quadratic's leading term is nothing to within a millionth of its
parts (f32's reading of the six numbers, so a focal point written on
the circle is taken as on it), and t is the line's one root. A focal
circle equal to the end circle about the same centre is no cone at
all, and paints nothing, as canvas's rule has it. Spread pads, repeats
or reflects t. At an offset
two stops share, the later stop's color holds from it on. Between stops
the color is interpolated in sRGB, straight, then premultiplied: SVG's
rule, and what browsers do for SVG gradients. CSS Images 4's
premultiplied rule is for CSS gradients, which this is not.

**Compositing.** A covered cell's factor is its coverage (within a
rectangle clip, of its part inside) times the clip mask there, if any, times the
op's opacity (fill or stroke opacity times the
shape's), rounded once: `(cover × mask × opacity + 32512) / 65025`. The
source is each premultiplied channel times that factor, divided by 255
rounded, and goes over the target, whose channels are kept at
255 − its alpha, divided by 255 rounded. Division by 255 is exact
rounding: `((v + 128) + ((v + 128) >> 8)) >> 8`.

**Clips.** A clip shape's map is the fit, then the use's transform,
the clip's own transform, the bounding box's unit square for
`Units::ObjectBoundingBox`, and the shape's transform, outermost first
(td-svg/DESIGN.md §3 gives the order and the text it follows). A use
whose clip is a rectangle is exact: at most 8 shapes, each a move and
three lines, or four back to its start, each along the other axis than
the last (closed or not, moves after it that draw nothing allowed, so a
`<rect>` with no radius, a path of `h` and `v`, and td-svg's viewport
clips, a unit square under the viewport's box, all qualify), under a
map with no rotation or skew (b and c exactly 0), and one of them
holding the rest. Its rule does not matter. The span's rectangle uses
meet in one device rectangle, which td-ui cuts the shape's lines to
before it covers them (`Rasterizer::fill_within` and `stroke_within`),
each cell it cuts folded on its part inside: the area of the shape
within it, at any fractional edges, wherever that part winds alike (an
even-odd hole or a nonzero overlap the clip's side crosses included),
as a whole cell is where it does (td-ui/DESIGN.md, "Rules").
The shape's region is cut to the pixels it reaches; a meeting of no
area clips everything, as a rectangle past td-ui's 2¹⁰⁰ does. Every
other use of the span is drawn into a mask, within that rectangle. The
mask covers the pixels where every such use's clip shapes' points,
control points included, reach under their maps, a pixel more each
way, within the target and the rectangle, and the shape's region is
cut to it. Each clip shape is filled
over the pixels its own points reach within the mask. A clip shape
whose points td-ui refuses as past its bounds (a chain of large
transforms reaches 10³⁴ where td-ui fills to 2¹⁰⁰) makes its use clip
everything, and so the span, rather than refusing the picture. Each
use's clip shapes are filled by their rules and added, a
pixel's sum taken at most to full: the union is a saturating add,
`min(1, a + b)`. Two clip shapes that meet at an edge then sum to full
coverage there, with no seam, which screen (`a + b − ab`) and max would
leave. The price is where partial edges overlap within a pixel: there
the sum over-covers it, up to the whole pixel where two half-covering
edges lie on one another. Two uses intersect by multiplying, rounded.
The rectangle and the mask are kept, and shapes after them that share
their span and target are drawn through them without making them again.

Through a mask, coverage times mask is not the area of the
intersection. A shape's edge that lies on its clip's edge covers that
pixel by its coverage squared, a quarter for a half, where the exact
area is the half, and edges parallel within a pixel suffer as well as
coincident ones. Rectangle clips no longer do. What remains is the
other clips. The icons are the Adwaita 44 and 40.1.1 scalable sets'
files that name a clip-path, each given a viewBox from its width and
height where it has none (4 of them): td-svg draws 29 of them through
336 clips, 217 of which this reads as rectangles; most of the rest are
rounded diamonds (Cairo's exports of shapes drawn twice, the clip
inside the shape's outline by about a unit), nested within a
rectangle, whose edges parallel the shape's within a pixel at 16 and
48. Each icon was painted by the mask alone (the commit before the
rectangle path) and by this, and compared with this painting it 8
times larger, box-filtered 8 by 8, each channel's mean of 64 rounded
to a byte (the figures hold only so). The rectangle path changed 538
pixels in 19 icons at 16 pixels (389 nearer, 121 farther; of the
changed, those more than 8 levels off went from 330 to 311, of all
7424 pixels from 1053 to 1034; the worst changed 95 to 71) and 1518 at
48 (1325 nearer, 167 farther; 839 to 571 of the changed, 2511 to 2243
of all 66816; the worst 95 to 65); at 256 the rectangles' edges fall
on whole pixels and 8 changed. Folding a cut cell's part inside alone
changed none of them: no icon winds 2 where a clip cuts. Icons with any
pixel 8 levels off stay 27, 28 and 28 of 29: the diamonds, and the same
reference's disagreement where translucent or antialiased edges of
separate shapes meet in a pixel, which unclipped icons show as much (41
to 335 pixels of 2304 at 48). Against librsvg 2.58 the share of those
icons' pixels more than 8 levels off went from 9.04% to 7.85% at 16,
3.83% to 3.32% at 48, and stayed 1.23% at 256.

**Layers.** A `Push` makes a layer of its bounds, mapped, a pixel more
each way, within its parent, cleared. The ops up to its `Pop` draw into
it, and the `Pop` composites it at its opacity over its parent or the
picture: each pixel scaled by the opacity, rounded, then over. Layers
nest `td_svg::MAX_LAYERS` deep. More, or a `Pop` with none open, or a
layer open at the end, is `Error::Layers`; td-svg's drawings balance, so
only a drawing td-svg did not make could meet it.

Fill and stroke scratch spend reservation attempts through the caller's
`term` budget whenever the rasterizer needs more capacity.

**Memory.** Every byte is charged to `term` before it is had: the
picture's 4 a pixel, which its `Resident` then holds; the rasterizer's
scratch, `Rasterizer::scratch_bound(width)` at `MAX_EDGES`, while the
picture is drawn (3.1 MiB at 256 pixels wide and 3.6 MiB at 8192,
nearly two thirds of it edges with the half their last doubling leaves
while it moves); each layer's 4 bytes
a pixel of its rectangle while it is open; and a mask's byte a pixel of
its rectangle while it is kept, with as many again while a second use
is made. A span whose uses are all rectangles holds no mask. `MAX_EDGES` is 2¹⁶ edges a fill or stroke (2 MiB of edges), a
caller's limit on td-coverage's rasterizer (td-coverage/DESIGN.md, §2;
td-ui re-exports it); the costliest op of the corpus below made 5118. Past it an
op is `Error::Edges`, which refuses the picture. The rasterizer lets
room above td-ui's retained 16384 edges go after each cover, so what it
holds between ops stays within that, whatever `MAX_EDGES` admits. The
most any corpus drawing held at once was 3.2 MiB at 256 pixels and 8.7
MiB at 1024, 2.2 times its picture's pixels, with the scratch charged
before td-ui's bound was made exact: 0.6 MiB above the parts at their
most, where the bound now counts 0.75 MiB above them for a part's old
room while it moves.

**Work.** `work` is spent before what it pays for, save a fill's or
stroke's row units when it reports its whole or nearly whole region (at most 5 a
row, settled just after its cover), and the picture is refused
`Error::Work` at the unit it would go below zero. A pixel
cleared costs 1, a layer's pixel 2 (cleared, and composited at its pop),
charged as the layer is pushed. An op costs 32 whatever it draws, its
set-up td-ui does not charge. A fill or stroke is charged its region's
cells before td-ui covers it, 1 a cell for a color and 24 for a
gradient, whose color is found for each (50 to 75 ns against 5): every
cell td-ui reports is paid for, a solid run's whole length included,
whatever its coverage, mask or opacity leaves of it, and so is each of
the region's rows, which td-ui's sweep visits whether or not it reports
a cell of it (1 a row for a fill, 5 for a stroke's finer rows); the
region's cells it did not report are given back after, but for those.
A run of a color, a span or a solid run, is composited along its row,
through a mask too, each cell rounded as a single cell is. What td-ui charges the
cover itself is spent from what is left, at most `DEFAULT_FILL_WORK` an
op. So the least work a picture paints with is its total or, if more,
the most it held at once, an op's region charge with what came before; a
unit short of that it is refused. A mask costs a unit for each segment
of its clip shapes, read twice (for the mask's rectangle and each
shape's own), and a pixel for its clearing as it is had, for a second
use's, for each use past the second's clearing and for each use
multiplied in; each clip shape costs 32, and a pixel of the region it is
filled over, before td-ui fills it. A rectangle use costs 32 a shape and
a unit a segment, read once, and no mask. `cancel` is read before each op and
each clip shape, and every 64 rows a mask's use is multiplied in, a
layer is composited or a fill or stroke reports: found there, the op
paints no more and td-ui's sweep runs out unpainted (a radial gradient
of 32 stops over 4096 pixels, 1.1 s whole, returned 15 to 20 ms after
cancel was set).

A unit takes 2.0 ns over the corpus at 4096 pixels, and its ten
slowest drawings, each the best of three, at most 3.1 ns, on a machine
with a load average of 3; on one loaded to 16 the corpus ran 2.3 to 3.3
ns. Hostile drawings were timed by
`hostile_drawings_take_at_most_five_ns_a_unit` (ignored; run alone with
`--release`), at 1024 pixels with a load average of 11 to 14, each
the most of five runs (the least was within 0.2):

```text
faint fills (100 of 1/255 over all)        1.7 ns a unit
fills of no level (16,000)                 0.4
fills masked out (50 in a frame's hole)    0.9
a clip of 30,000 shapes                    2.8
a clip of 200 shapes over all              1.3
16,000 small fills                         2.3
40 layers over all                         1.8
16,000 pairs of specks, filled             1.2
16,000 pairs of specks, stroked            1.0
100 fills through a clip over all          2.4
100 half-opaque strokes through one        2.9
100 fills through a rectangle over all     1.7
100 half-opaque strokes through it         1.7
200 half-opaque fills through a rectangle
  2.25 pixels wide                         3.6
200 half-opaque strokes through it         4.2
40 half-opaque fills of 512 slivers 1.5
  pixels wide every 2, every row a span    4.4
radial gradients of 16 stops over all      2.7
```

Through a rectangle a row's run ends at its right side and that cell is
read alone, where before every row past it was one span (211 and 631
million units for the fills and strokes through it, against 107 and
109); a run of up to 8 cells is reported with the cells the sides cut,
one report a row through the narrow one, where three made its strokes
4.9 ns a unit; and a stroke's clipped pixel row is charged 8 units more
for its cut cells' folds.

Loaded to 16 the first eight ran up to 3.3 ns a unit, and at 4096
pixels the gradients took 2.6 and the rest at most 2.5. The specks,
two at opposite corners of each path, ran 1.0 ns a unit at 2048 by 8192
filled and stroked. Before these charges the review measured 1900 ns a
unit for the faint fills, 2.7 s at 256 pixels for the clip of 30,000
shapes inside one mask (690 s at 4096, and 500 s for the 16,000 fills
of no level, were extrapolations), 106 to 116 ns a unit for the specks
before rows were charged, and 6.0 for the fills through a clip before
a masked run was composited as one. A test that is
not ignored, `hostile_drawings_are_charged_at_least_their_floors`,
counts each at 64 pixels against a floor of the units its cost asks.

Over 650 icon-theme and diagram drawings (Adwaita 40 and 44, colord,
xorgproto's kbproto, an Apache logo and a mail server's logo), each
given a viewBox from its width and height where it had none, nothing
was refused at any size from 16 to 256 pixels square or at 4096. At 256
the median drawing spent 147,185 units (0.24 ms) and the costliest 12.5
million (11 ms); at 4096 the median 36 million (83 ms) and the costliest
2.8 billion, about 170 units a pixel; the slowest took 3.2 to 3.4 s.

**Tolerance.** `td-svg-paint/tests/vector.rs` paints drawings against an independent
painter in f64: a pixel whole or empty where a 17 by 17 lattice of its
sixteenths, its sides included, agrees, else 64 by 64 samples, curves
in chords, the paint at the pixel's centre and compositing unrounded. Every channel is within 2 levels at 24 pixels,
and within 3 at 48 and 61 in the long run, with up to five translucent
fills rounding each by half a level. Pixels a curve crosses are let 12
levels, the coverage td-ui's flattening to a thirty-second of a pixel
moves; 6.8 is the most read. Against librsvg 2.58, over the 546 square
drawings of the corpus at 16, 48 and 256 pixels, premultiplied, an
icon's mean difference was at the median 0.20, 0.08 and 0.02 levels
(0.87, 0.36 and 0.09 at the 95th percentile), and its share of
channels beyond ±8 at the 95th percentile 2.0%, 1.1% and 0.2%. The
largest were what td-svg leaves out (an embedded raster image, filters
and masks) and the coincident clip edges above.

The tests also pin each gradient's formula at every pixel (spreads, a
gradient transform under a fit that does not commute with it, the
bounding box, focal points inside and outside and a focal radius,
straight interpolation and a repeated offset), clips by their exact
area (a rectangle, the bounding box, two nested with an even-odd ring,
an empty clip, two shapes meeting at an edge with no seam, another
clip's mask not reused, a mask made once for shapes sharing it, nor
one made for a nested layer's few pixels kept for the outer layer, two
and three nested uses each its own coverage, a rectangle reaching a
quadratic's and a cubic's control points, each of the use's, the
clip's and the clip shape's transforms and their order about a scale,
the clip's transform outside its bounding box, and a clip past td-ui's
bounds clipping all, a use's other shapes too; rectangle clips exact
on their edges and within a pixel of them where a mask reads the
square, two meeting exactly, apart or of no area clipping all, a
stroke through one, and a turned, a rounded, a curved-sided and a
four-cornered non-rectangle, nine shapes and an L masked), a group's opacity as
its layer's at two depths, one rounding for three factors and for a
solid run, a solid run with and without a mask cell for cell as single
cells are and whole in a layer off the device's top, strokes as td-ui's
under the fit and the shape's transform (dashes and their offset, a
miter within its limit reaching past √2 of the half width, stroke
opacity and a stroke-only shape's own, a gradient in the shape's user
space), the focal point on the end circle, relative to the circles in
user space and off it at 10⁻⁴ and 3·10⁻⁶, and a focal circle that is
the end circle, the work spent exactly and refused a unit short of the
most held (a fill through rectangle clips of one, two and three uses, a fill, a gradient, a layer, a stroke and a gradient's, a
fill or a stroke of no level by its own or its shape's opacity, a
clipped fill, a fill masked out, a clip of many shapes, and masks of
two and three uses), the memory charged exactly for the pixels,
scratch, a layer and a mask of one and two uses (none for a rectangle's clip), a layer's work
refused before its room, refusals for edges, size and cancel returning
every charge, and cancel found within 64 rows of being set as a mask's
uses are multiplied, a layer composited and an op painted, and before
each clip shape, and four icons byte for byte.

**The caller.** td-picture paints a page's SVG `img`
(td-picture/DESIGN.md, "SVG pictures are painted"), and holds it so:
- A drawing's work has its own budget, not td-web's `FIT_WORK` (which
  bounds fitting a decoded picture): td-web lends each attempt at an
  SVG picture at most `PICTURE_PAINT_WORK` (64 Mi units, about a third
  of a second at their slowest 5 ns, the corpus's median at 4096 pixels
  being 36 Mi), each picture `PICTURE_PAINT_TOTAL` (128 Mi), from its
  page's `PAGE_PAINT_WORK` (192 Mi, about a second); one refused is
  painted again smaller, then shown as one that failed
  (td-web/DESIGN.md §10, "SVG pictures").
- `PICTURES` (48 MiB) bounds it as it does a raster: an SVG is painted
  at its natural size at the window's scale, not at 4096, and a
  full-window one at 3840 by 2160 is 31.6 MiB of pixels and 3.33 MiB of
  scratch, which fit; one with a layer as large again does not at that
  scale, and is painted at half of it.
- A drawing with no viewBox is fitted as an image (`Options::image`,
  td-svg/DESIGN.md §3): as if it had one of its own width and height,
  so one painted at another density is scaled whole, not drawn at its
  own pixel size in the corner.
- `paint_onto` fits the drawing to a box of a fractional size and
  stretches that box onto whole pixels, each axis by its own factor, so
  a picture whose natural size is not whole pixels is painted edge to
  edge. `PIXEL_WORK`, a pixel's clearing, is public so a caller holds
  an attempt to the pixels its work clears.
- A painted picture is an `Inline::painted`: its natural size is its
  drawing's, in 1/64 CSS px, whatever pixels it was painted in, and is
  laid over its density, its own or a relayout's (`Shown::at`); a zero
  side lays it 0 with no ratio. One with a natural ratio and no
  natural size is an `Inline::ratio`: its intrinsic size is the ratio
  alone, kept to one part in 2^24, at any density, which td-layout lays
  filling the width it has. `Inline` keeps its natural size as `u32`s,
  as a layout's sizes are, and its density as an `f32`; the box a
  picture was painted for and its serial add 8 bytes each, 128 in all;
  a `FitCopy` keeps the serial of the picture it was fitted from, 8
  bytes more each, charged to the pictures term with its copy.
- Each `Inline` made has a serial of its own, from a 64-bit count that
  never comes round again, kept by its `with_*`s and set in every copy
  fitted from it (`FitCopy::from`). A layout shares an older one's copy
  for a box of the same size only when the picture laid there has the
  copy's serial: another, a `source` switched, a picture painted again
  or one replacing it, is copied anew from its own pixels, so no copy
  of a picture let go is drawn for the one after it. The serial is not
  a pointer, so a new picture at a freed one's address is not mistaken
  for it, and keeps no old picture alive past its caller's last share.
- An `Inline` may keep its SVG body (`Inline::with_source`), shared and
  charged where its caller keeps it, for painting it again; it travels
  with the picture into every `Set` and is let go with it.
- It is painted first at its natural size; a box of another size fits
  those pixels as it would a raster's until td-web paints it again at
  that box (td-web/DESIGN.md §10, "SVG pictures"), in the pixels the
  copy for it would have: the box's, or over `copy_factor` past td-ui's
  bounds, the factor `Laid` fits the box's copy at. A picture painted
  for its very box (`Inline::with_box`) in pixels each side the box's
  over a factor rounded up, the copy's factor or two, four or eight
  times it, the sizes a painting again halved for its work or room
  comes in (td-picture paints one for a box at its halvings alone),
  holds the box stretched onto them: `fit` draws it at that factor with
  no copy, as it draws one whose box is a whole multiple of it, cut at
  the box's edge by less than one of its pixels. Past td-ui's bounds
  that is just what the copy is; within them a copy would fit it to
  the box exactly, so the cut is the cost of drawing with none. Any
  other picture of such a size, a first painting made for no box, one
  painted for another box or a decoded one, is copied and fitted
  exactly. A navigated SVG document is not shown.

## 6. An inline drawing written out

`Tree::drawing(node)` is whether a node is an inline drawing: an SVG
`svg` element whose ancestors are HTML elements up to the document. One
inside another `svg`, inside a `foreignObject`'s HTML however deep, or
in a template's contents is not; it is part of the drawing that holds
it, or of none.

The tree records the ranks of drawings that may reference page
variables, including sheets and escaped spellings in style, color
and font-size attributes. For these, `Laid::drawing_properties` shares the root's
computed map. `Laid::drawing_revision` carries that map's two-word
fingerprint across refits and fresh cascades. Other drawings have a
constant zero key so a change to page variables leaves them alone.

```text
Tree::svg_markup(node, out: &mut BudgetString, most: usize)
    -> Result<(), MarkupRefused>
```

appends a drawing to the caller's `out` (td-alloc/DESIGN.md's growable
caller storage) as markup td-svg reads back as the same tree, td-svg's
reader being td-html's:

- a script may append an HTML `style` under an SVG element. Outside
  integration points write it as a drawing `style`, keeping only its
  direct text and attributes. Its sheet stays in the closed drawing.
  Nothing in it enters the page's style set or starts a fetch.
- skip other script-created subtrees whose element name cannot be written
  back in SVG foreign content with its original spelling, including
  names that switch the parser to HTML (`svg_tag_round_trips`).
  Write each remaining SVG element by its name as stored, which td-html's foreign
  content case-fixes again on reading (`viewBox`, `clipPath`), and each
  attribute with its prefix (`xlink:href`, `xml:space`,
  `xmlns:xlink`), which it adjusts again into the same namespace;
- each value in double quotes with `&`, `<`, a carriage return and `"`
  escaped, and each text with `&`, `<` and a carriage return, so an
  entity's text reads as itself and a carriage return is not made a
  line feed;
- an element with no child, or a `foreignObject`, self-closed, as
  foreign content acknowledges; one whose children are all left out
  is written open and closed;
- no comment, nothing of a `foreignObject` but itself, and none of an
  integration point's child elements. Keep only direct text under
  `title` and `desc` because td-html parses elements there as HTML.

The walk is iterative, entering and leaving each node once by its
links, so a drawing as deep as td-html's tree is written without
recursion. Each node visited counts one byte against `most` beside the
bytes appended, so a drawing that writes little for its nodes, of
comments alone, is bounded by its nodes too; what `out` held before
counts for nothing. Past `most` it is `MarkupRefused::Past`; a node
that is not a drawing is `MarkupRefused::NotDrawing`; `out`'s budget
refusing room is `MarkupRefused::Memory`. On any refusal `out` is cut
back to what it held, its earlier contents left alone. Nothing in the
drawing is fetched or resolved here: its references are td-svg's,
which reads the closed document it is given.

`Tree::over` lists each drawing among `Tree::all_pictures`, in tree
order with the `img`s. `Tree::same_images` compares the full list.
`Tree::pictures` gives the first `MAX_PICTURES` for callers using a
fixed prefix, with those past it counted by kind in `Tree::past`.
One inside another, a `foreignObject` or a template's contents is none. Nothing inside a drawing, or any subtree that is not
HTML, is the page's: an `img`, a `style` or sheet `link`, a `base`, a
`title` or a link in a `foreignObject`, `title` or `desc` is not
listed, applied or fetched, nor a fragment's target (`Tree::target`),
which a drawing is by its root's `id`. td-dom projects a drawing as a
leaf and td-layout lays it as a replaced box (td-layout/DESIGN.md §5),
so its text is not laid; td-web paints it from this markup
(td-web/DESIGN.md §10, "Inline drawings"). `paint` draws a drawing with
no picture, not yet painted or refused, as nothing: no placeholder
frame, as a browser draws a broken inline `<svg>`, but its link's
`SELECTED` frame when that link is marked. It knows a replaced box for
a drawing by its node's SVG namespace, td-layout replacing only an HTML
`img`, a drawing and a form control (which `controls` knows and paints
first), not by `Tree::drawing`'s walk up its ancestors, which no redraw
takes. A replaced box's picture that is a clear pixel beside its
natural size (`Inline::blank`: a drawing `Blank::Measured` only, or an
image `Blank::Empty` at any box) is laid with no copy fitted, its box
recorded and nothing drawn in it (`Laid::blank`); in a link marked it
is framed as the link, but its `alt` text is not drawn, as a picture
there is. The layout box (`Laid::replaced`, `fit_box`) stays
a block's content box or an inline picture's border box. The fitted
bitmap may differ from that box. [CSS Images 3 §4.5](https://www.w3.org/TR/css-images-3/#the-object-fit)
`object-fit` defaults to fill. Contain and cover preserve natural
proportions inside or across the box. None keeps density-adjusted
natural size, scale-down chooses the smaller of that and contain.
A ratio alone uses contain for the natural size. The object stays
centred, clipped to the original box and its rounded corners. Device
dimensions govern reuse of fitted pixels. Find the least whole scale
factor fitting the picture budget by bisection, including for an
extreme cover ratio. A vector repaint reads the object's size in CSS
px (`laid_size`) and device pixels (`laid_box`), even where no copy fit
the budget. An object outside the drawable size range joins the usual
refused copies and has no repaint target. Custom object positions are outside this
subset.

What td-svg reads of the written drawing differs from what it would
read of the subtree itself only by what is left out:

- an `id` on a dropped node, which td-svg's id index (`build::ids`)
  would have taken: a `foreignObject`'s `div`, or HTML in a `title`
  holding one; a reference to it resolves to nothing, or to another
  element of that `id`;
- a `<style>` in an `svg` nested inside a `foreignObject`, or inside
  HTML in a `title` or `desc`, whose sheet no longer applies;
- a `<style>`'s text parted by a comment, which td-svg takes as two
  sheets and the written drawing as one: the one is the browser's
  reading;
- two texts a left-out node parted, which read back as one.

None of these reaches past the drawing: what a page writes changes
only its own drawing.
