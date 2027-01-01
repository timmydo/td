# HTML documents as CSS subjects

td-dom connects td-html's borrowed document tree to td-css's selector
boundary. It is a standalone `no_std` library (`td-std/DESIGN.md`)
depending only on those two crates and td-alloc. td-web consumes it
through td-layout (td-web/DESIGN.md §10). It fetches nothing, performs
no layout or painting, and does not change the resident HTML renderer.
td-html itself has no td-css dependency, so its existing users gain no CSS
closure.

## Projection and API

`HtmlTree::new(&Document)` builds navigation for the HTML elements reachable
from the document root. `with_state` additionally borrows a `StateProvider`.
Both allocate through the document's shared budget. `with_budget` and
`with_state_and_budget` instead use a caller-selected budget, allowing a
page to put its tree and index under separate children of the same root.
The selected budget admits the two arrays' reservations. The document's
cumulative parser charge is not charged again. Each index
owns both array charges until it drops, including spare element capacity;
multiple indexes overlap in their shared ancestors. Refusal returns no
partial index and releases every partially acquired charge.
`element(NodeId)` validates membership; `elements()` visits actual document
order, parents first, which can differ from arena allocation order after
formatting repair. Handles are cheap `Copy` values borrowing the index and
original element. IDs remain local to their document. The document and
state provider must outlive the index; the API exposes no mutation.

Rendering indexes a parse or a snapshot (td-js/DESIGN.md, "Rendering
updates"). For script queries a `LiveIndex` holds the links of the live
mutable document's tree apart from any borrow of it, in the document's
budget, and watches the nodes they come from (td-html/DESIGN.md, "Mutable
document"), so it stays `current` from one query to the next until an
edit changes what it holds: a projected element's or the document's child
list, or whether a text child of one is empty. Attributes and states it
does not hold, and reads live. `LiveIndex::query` lends it as an
`HtmlTree`, the same projection, until matching ends, with a state
provider td-js-web uses for live checkbox states and to withhold the value
attribute of private HTML inputs from script queries. Rendering keeps
the markup attributes but td-css filters private input values before
selector lookup, including inside `:has()`. The query receiver must be
the document, a fragment or a live element. An element of the document's
tree needs no walk; from any other the root is found by
walking at most td-html's MAX_DEPTH parents, and a detached tree is linked
in the same arrays, at the cost of its own size, until the next query
clears it: a slot is in one tree at most, and a query's tree knows no
element of another. A query can see ancestors and
siblings outside the receiver, even in a detached subtree. For an
element in a document fragment, projected top-level siblings remain
linked with no element parent. `candidates()` walks the links of the
receiver's strict descendants in tree order. A fragment receiver selects
all eligible descendants in its tree without an element scope. This
includes an open shadow root or a template's contents queried by
script. Queries within the fragment never reach the host, and
queries of the host never enter the fragment.
An excluded receiver has none. The element receiver remains `:scope`
for every candidate. For a document query and during styling, `:scope`
is the document element, also the only element matching `:root`.
A detached tree has no document element. A query can stop index
construction through its cancellation callback, polled before the
first step and every 1,024 steps thereafter (`Error::Work`).

The projection excludes foreign elements and their entire subtrees,
including HTML descendants of foreign integration points, but for an
inline drawing: an SVG-namespace `svg` whose parent is projected is a
subject, linked among its HTML siblings as an element is, and a leaf, its
own subtree excluded as any foreign subtree is (a nested `svg`, a
`foreignObject`'s HTML and that HTML's own `svg` among it). Its tag name
is `svg`, so type, class and attribute selectors, `color` and display
reach it, and its parent and siblings count it as browsers do: a parent
holding only it is not `:empty`, and `svg + p` matches. It is itself
`:empty` only when it holds no element and no nonempty text, its children
looked at until both are seen, each a step of the index's work bound,
which the walk, not entering them, leaves; `has_text` is its nonempty
text alone, and `Element::empty` says what `:empty` matches. The document
projection cannot reach detached template contents or detached
formatting nodes. The HTML template element itself remains a subject
with its ordinary child list. All structural selectors, including `:empty`, describe this HTML
projection: an element with only a foreign child other than a drawing is
empty in that model. This is an explicit limitation until the styling
boundary can address foreign namespaces. It does not remove those nodes
from the document API.

`ElementRef` implements `td_css::selectors::Element`. Its `class_key` is
the node's arena index, unique in the one document a cascade observes.
The class attribute stays stable for that computation, including in a
borrow of a live tree. Parent, previous/next
sibling and first-child queries are element-only, excluding text and
comments. `place` answers an element's place among its siblings from
either end, and among those of its type where its parent's children are
of at most `MAX_PLACED_TYPES`, 16, types; children of any type past the
first 16 td-css counts by walking. `has_text` observes nonempty direct text children, including
whitespace; comments do not count. HTML names and unnamespaced attributes
come from the parser. `attribute` finds an HTML element's attribute by
its name ASCII case-insensitively, td-html's names for one being
lowercase, and a drawing's by its name exactly, as SVG's case keeps it
(`viewBox`). An `a` or `area` with an href attribute is a link,
even if the value is empty. No URL is fetched or validated here. An
HTML `button` is laid as an inline-block where its display computes to
`inline` (`Element::inline_as_block`; HTML's rendering of a button),
so a page's `all: unset` leaves it a box of its own.

The default state provider returns false for all dynamic states.
A caller can supply them through `StateProvider::state(NodeId, State)`
and must keep them stable throughout a matching operation. It owns
hover, active and focus-within propagation, focus, target, checked
and showing popover state. Only public empty text fields may report `PlaceholderShown`.
td-css reads the current tree for disabled, enabled and required.
For native disclosures a provider can supply the effective presence
of an HTML details element's `open` attribute (an added attribute has
the empty value) and identify its summary for the layout walk.
A summary that computes to inline gets an inline-block box for
pointer and keyboard activation, as a button does.
Without that projection matching reads the parsed attribute as usual.
There is no visited-history query, and td-css's visited selectors remain
false.

The caller supplies stylesheet order, the media environment, inline style
text, the parent's computed values and the computed root font size to
td-css. The adapter neither stores computed styles nor silently substitutes
defaults after a refusal. A layout consumer chooses its own retention and
refusal policy. Source encoding and resource fetching remain caller work.

Before building an index, `projection_root` can rule out an element by
walking its live parent chain, one visit per node and no allocation.
It allows only an HTML chain above the subject, which can itself be
an inline drawing. A parentless element is detached. Return the
document or fragment reached for a possible subject. A fragment can
supply layout children to a shadow host. The caller knows which
fragments have hosts.

## Bounds and cost

`MAX_INDEX_NODES` is td-html's `MAX_NODES`, 262,144, including document,
comment, text, fragment and detached nodes. Membership/link storage has
one fixed entry per arena node, and a second preallocated vector holds
HTML element IDs in document order. These arrays are admitted before
allocation. `MAX_INDEX_BYTES` is the sum of their maximum payloads:
10 MiB on the current target (36-byte link entry plus a 4-byte NodeId),
excluding allocator metadata, the index object and the borrowed document.
`index_bytes()` reports the actual allocated array capacity cost.

Construction walks the ordinary document links once, then visits each
element twice to place it among its siblings, its name compared with at
most `MAX_PLACED_TYPES` others, and charges each visited node, ancestor
ascent and element placed to `MAX_INDEX_WORK`, four times
`MAX_INDEX_NODES`. Refusal returns `Error::{Nodes, Work, InvalidTree}` or `Error::Memory`
with td-alloc's limit/overflow/allocator error and
no partial index. The immutable Document API cannot construct invalid or
cyclic links, but index lookups still validate IDs. No recursion, unsafe
code, unchecked indexing or production panic is used.

Selector navigation, place and text-presence callbacks are constant-time. They
never scan arbitrarily many comments or text nodes between elements.
On a parsed document attribute lookup visits at most td-html's
`MAX_ATTRIBUTES_PER_TAG` (256) entries, even after repeated html/body
tags merge attributes. A script may add more within the live byte
budget. For both live queries and snapshots, `attribute_count` and
`link_attribute_count` report the actual count for td-css to charge.
Name/value length and document allocation/work bounds remain
owned by td-html/DESIGN.md. State-provider execution is caller code; the
adapter cannot bound time spent there. td-css retains its own selector,
matching, stylesheet and substitution bounds.

## Test contract

Small in-memory tests parse HTML and cascade `HTML_UA_CSS` with author and
inline declarations, asserting display, colors, inherited font size,
font-relative lengths, custom properties and calc(). Navigation tests
cover comment/text gaps, repaired parent order, templates and foreign
isolation. State tests cover caller-reported interaction and visited
privacy. Dense-document and counter-edge tests pin the index ceilings.
Injected refusal covers both index allocations; shared-root tests hold
two indexes together, deny the next, and verify complete release on drop.
There are no filesystem test fixtures or external test dependencies.

The resident renderer remains covered by the frozen pre-workstream
plain/rich differential described in td-html/DESIGN.md. The adapter cannot
alter those render paths and none of their consumers changes here.

## Whole-page measurements

The scratch corpus recaptures the same eight public URLs as td-css's
corpus: Wikipedia's CSS article (including MediaWiki load.php sheets),
MDN CSS, Bootstrap's cheatsheet, Debian, kernel.org, the Rust Book chapter,
The Guardian and GitHub's Rust README. These are fresh captures, not an
assertion that a site's bytes stayed identical to the earlier CSS run.
Only HTML, inline styles and linked stylesheets are fetched; no script,
import, font or image resource is fetched. Stylesheet order follows source
order; link/style media attributes wrap their sheets in a media query.
Unsupported CSS retains td-css's documented behavior.

Each sample is a separate release process on the development host, with
file reads outside the timer. Total time includes HTML parsing, index
construction, CSS compilation and one parent-first cascade of every
indexed element, retaining all computed styles in this harness. RSS is
Linux VmHWM for the whole process, including input HTML, stylesheet text,
compiled rules, the document, index and retained styles. Parse-only RSS
comes from a separate process without stylesheet loading. Measurements
are observations under host load, not portable performance thresholds or
allocator bounds.

Desktop uses screen 1280x720, 1 dppx, light and no reduced motion. Other
runs use screen 390x844 dark, print, and desktop interaction (first link
focused and hovered with its ancestors, checked inputs/selected options
reported from attributes). Every sheet set compiles and every element
computes in all four configurations, with zero refusals. Unsupported
selectors/properties still get skipped; this is a workload test, not a
visual rendering oracle. The maximum match work observed is 50,047 steps
on Wikipedia mobile, below td-css's 150,000-step ceiling.

| Page | HTML bytes | Nodes / attributes | HTML subjects | Parse ms | Parse-only peak MiB | Desktop total ms | Peak MiB across configurations |
|---|---:|---:|---:|---:|---:|---:|---:|
| Wikipedia | 635,870 | 12,607 / 13,871 | 6,404 | 14.2 | 7.5 | 276.0 | 26.9 |
| MDN | 328,385 | 8,164 / 3,411 | 5,063 | 11.8 | 4.9 | 934.9 | 131.9 |
| Bootstrap | 96,197 | 3,770 / 1,999 | 1,364 | 2.8 | 3.4 | 52.8 | 16.5 |
| Debian | 15,863 | 713 / 388 | 267 | 0.6 | 2.6 | 3.4 | 4.0 |
| kernel.org | 20,436 | 857 / 322 | 321 | 0.8 | 2.6 | 4.6 | 4.1 |
| Rust Book | 34,512 | 696 / 285 | 237 | 0.9 | 2.8 | 5.3 | 4.4 |
| Guardian | 1,543,653 | 5,794 / 9,573 | 4,608 | 56.8 | 7.8 | 563.3 | 102.3 |
| GitHub | 320,616 | 3,099 / 5,748 | 1,854 | 11.8 | 4.4 | 299.5 | 38.0 |

MDN and Guardian's stylesheet/custom-property retention dominates their
full-process peaks. The largest index in this corpus is 352,996 bytes
(Wikipedia). The separate resident renderer's measured cost model remains
unchanged; these figures must not be substituted for its input/output
budget estimates.

Capture identity (HTML fetched 2026-11-11 02:03 UTC); no corpus bytes are committed.
CSS bundle hashes concatenate each fetched sheet in source order, without
media wrappers.

| Page URL | HTML SHA-256 | CSS bundle SHA-256 |
|---|---|---|
| [wikipedia](https://en.wikipedia.org/wiki/Cascading_Style_Sheets) | `7ac5bb7612c91b2b48ba95553b1eb8b4abeaa26deef7dc3a54e11a9f82694f6d` | `207a52c3cc03872c29c56db5a75f7967cfe42a57e0992a8b9ae91630424bdb3f` |
| [mdn](https://developer.mozilla.org/en-US/docs/Web/CSS) | `9b160b4a7eebfc6af06bfb21c692906e2a1dd21f47057c21c23dc4fbb436e12f` | `3ee720105e4b74b0bb001a59cedabc70ae12ee48e3aa8959219e38375b16f853` |
| [bootstrap](https://getbootstrap.com/docs/5.3/examples/cheatsheet/) | `01594c4e79d9a6c259ece6618555f77f683559c8a98777c5333784dd12dcf807` | `59a1c805b99de2d0323ff0871a4b7d0f52feb3de3cbf30b5e5dbb89afabefed3` |
| [debian](https://www.debian.org/) | `06bdc137f5ecc3dfc8ec29ce208b46dd1e1baa82812e52c06aae1987adc1757d` | `d6bc6ba5aac22ba1665b81f68917b0b9b538f38fe17f14695ec7cb5068cabffc` |
| [kernel](https://www.kernel.org/) | `10287f13e3e67c2acc89374f191087a61481478c41438446df91637f80eec29a` | `03b2a8c8c1f8a5b1f286e4c267b3a0d8e07c94aa470f4f23a4b72be926216075` |
| [rust](https://doc.rust-lang.org/book/ch03-01-variables-and-mutability.html) | `f06a10a850287ef35db88d0f0080d269eea9f736f0e295e22d803ab7b635b7ce` | `0c5acf47d333c75690d853a4d78b9657ac2e87a8745f3f7a4a67768182f787d6` |
| [guardian](https://www.theguardian.com/international) | `f14b58518043958d441f24f8a67f74fc9dae607617b903c07e2e9762aa83b0b5` | `10fcc965c474f69bf7aa60d4ab955ef786fbb003684576892b71278f41e47aae` |
| [github](https://github.com/rust-lang/rust) | `774b91d32b26d5551e53e567ae8b9250853920f593084a5d4c9e4c7441b6028f` | `5ffb4bf52419c47f0e3ef2353ec2075e939761ed09399e2bc36ef95e15b2e4f0` |
