# td-pdf-view

td's PDF viewer: `td-pdf-view FILE`, run on a host, shows a document's
pages in a td-ui window, each tile painted on a render thread by
td-pdf-paint (td-pdf-paint/DESIGN.md), the library that holds the
painter and the view. This document states the program. td-mail opens
a PDF attachment in it, and td-web a PDF it does not show (its
`Ctrl+O`), on a host, finding it beside their own file where
`./install-apps` puts them (td-ui's `viewer`, td-pdf/DESIGN.md §8.5).
The program on td, find and links are the roadmap's (td-pdf/DESIGN.md
§8.4, §8.5 and §8.7) until they land and state themselves here.

## 1. Scope

The program opens the one document it is named, or reads standard
input, and nothing else of its own: the pinned faces, its theme and the
compositor are td-ui's to find (`face_file`, `theme_file`,
`wayland::endpoint`). It runs no program and follows no link.
`tests/confinement.rs` holds its sources to that, and the manifest to
td-alloc, td-pdf, td-pdf-paint and td-ui, with td-test-compositor under
test alone.

## 2. The program

`td-pdf-view FILE`, or `-` for standard input, reads the document whole
into storage charged to the document's budget, refusing it past
td-pdf's `MAX_INPUT`, its room doubled as it fills but never past that;
hands it to the render thread and waits for it to open: a document
that does not open is refused on standard error, naming the file,
before any window, the program ending with exit status 2 (td-ui's
`viewer::REFUSED`) so a program that started it can open the file
another way; any later failure ends it with 1. Then it connects to the
compositor the environment names and runs td-ui's widget window, with
its pinned monospace face for the window's own text.

**The render thread** owns the document's bytes and the `Document`
over them until the program ends. It opens the document and lays out
its pages within `OPEN_WORK` (2³² units of td-pdf's) and tells the
window. Once the window first asks for a tile, it reads td-ui's pinned
Noto Sans, Noto Serif and JetBrains Mono regular faces for unembedded
fonts, saying on standard error, once each, which it cannot find (and
for Serif and Mono, that Sans stands in), so a window that never opens
reads none. It paints one tile at a time; when the window lets it go,
it stops, its tile cancelled, and is joined. The window and it meet in
one mailbox under the window's budget (`BudgetShared`): a tile asked, a
tile done, and a cancel flag the tile's `Request` and `Effort` read.
Nothing queues: the window asks for a tile only once the one before is
done. A tile cancelled before the thread takes it up is refused before
anything is charged for it.

**Display lists.** The thread paints a tile from its page's display
list (td-pdf-paint/DESIGN.md §4), playing the page into one the first
time a tile of it is asked, so the page's content, fonts and images
are decoded once however its tiles pan and zoom. It keeps the lists
of up to `MAX_LISTS` (16) pages under `LIST_BYTES`, the one used last
kept longest: a new page's list, once played whole, lets the oldest go
when sixteen are kept, so a play cancelled or that td-pdf refuses lets
none go. A list its own budget refuses lets every other go and is
played again, once: a play so refused cannot say how much room it
needed, and letting the oldest go one at a time would play the page
again for each. The cost is that pages still in view are played again
at their next tile. A page whose list does not fit alone is painted
from the document, tile by tile, as before, and remembered (the last
sixteen such) so it is not played into a list again; its first tile
plays it up to three times, twice into a list and once to paint. A
play cancelled or that td-pdf refuses stops the tile, as a paint does,
and keeps no list.

**The window** asks for the first tile shown that it does not hold, top
to bottom and left to right, after every move and every tile done, and
sets the cancel flag when the tile it asked is no longer shown, so a
scroll or zoom stops the work it made moot. A tile cancelled is
dropped and asked again if it is shown again; a tile refused otherwise
is said on standard error, naming its page, and kept as refused so it
is not asked for again at that zoom. Painted tiles are kept up to
`MAX_CACHED` (64), charged to the cache's budget as they are painted.
A tile is asked for only once there is room for it among the tiles not
shown now, the one shown least recently let go to make it: a tile in
view is never let go for another, and a viewport showing more tiles
than the cache holds has as many painted as it holds and asks for no
more, rather than painting and letting go in turn. A frame
is the window's chrome, each page shown as white paper, and each tile
held drawn over its page as a picture; a page whose tiles are still
being painted shows its paper. The title is the document's name and
`page N of M`, N the page under the viewport's middle, or `no pages`.

Keys, as td-ui's keymap spells them: the arrows and `h`, `j`, `k`, `l`
scroll a line (48 pixels at scale one); `PageDown` and space, and
`PageUp` and `Backspace`, a viewport less a line; `Home` and `g` go to
the top, `End` and `G` to the end; `n` and `p` (`C-PageDown`,
`C-PageUp`) to the top of the page after or before the one at the
viewport's top, so a turn back undoes a turn on; `+` and `=` (`C-+`,
`C-=`) zoom in, `-` (`C--`) out, `0`, `w` and `C-0` fit the width; `q`,
`Escape`, `C-q` and `C-w` quit. The wheel scrolls by lines, and a drag
the left button began pans. F1 shows these in td-ui's key list,
spelled as `td_ui::keys::check` requires, which a test holds.

**Memory**, each a budget of its own:

- the document's, 768 MiB: its bytes, at most 256 MiB, and its object
  store (td-pdf/DESIGN.md §2);
- each tile's, a fresh 192 MiB: td-pdf's interpreter and content
  streams decoded within a 16 MiB limit, reckoned at eight times it
  (td-pdf/DESIGN.md §2), and the painter's (td-pdf-paint/DESIGN.md §3);
- the cache's, 65 MiB: each tile's pixels, at most a mebibyte, charged
  as it is painted and returned when the window lets it go;
- the lists', 128 MiB (`LIST_BYTES`): the pages' display lists, each
  page's paths, image pixels, glyph programs and text, and the lists'
  bookkeeping;
- the window's, 64 MiB: the layout (24 bytes a page), the title and
  the mailbox;
- uncharged: td-ui's window buffers, its pinned faces and their
  atlases, the three substitute faces' bytes as td-ui reads them, and
  the threads' stacks.

Work: 2³⁴ units of td-pdf's and 2³⁴ of the painter's for each tile; a
page played into its list spends td-pdf's for the tile that asked it,
each play its own allowance (up to three for an unfit page's first tile),
and a tile painted from a list spends only the painter's.

Not yet: tiles of the zoom before are not scaled while a new zoom's
paint, so paper shows meanwhile; a page whose list does not fit plays
its content again for each tile, fonts and images included; and what
a page met and did not draw, and the primitives the painter skipped,
are not shown to the person.

## 3. Tests

The render thread's own tests ask it for a tile and hold the picture
to the page, cancel one and ask it again, and refuse a document that
does not open. Its lists: a page asked twice is played once and the
list kept; a tile is painted from its page's list; the list used least
lately goes first; a play cancelled lets none go; a list refused is
played again, alone, once the others go; and a page whose list does
not fit is painted from the document and remembered, the last sixteen
such. The program's read holds a document to its limit and its room to
it, and says why it refused when it has room to; its key list is made
under its admission or not at all, and spelled as td-ui checks.
`tests/refusal.rs` runs the program on a file that is not a PDF and on
one that is not there: each ends with `REFUSED`.
`tests/control_process.rs` runs the program under the real headless
td-compositor (`native-compositor-tests`): its toplevel maps, and its
captured pixels show the page's two colours where the view lays the
page at the window's size, and the window's chrome beside it.
