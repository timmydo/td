# HTML text rendering and bounded references

The existing resident renderer owns its parsed tree and formatted text. Its
plain and rich output share rendering and preserve the existing layout,
link/image and named-reference conventions. Those whole-document APIs allocate;
they are not mail-service memory-admission interfaces.

td-html is `no_std` (`td-std/DESIGN.md`): it takes its heap types from
td-std and its document parser's fallible storage from td-alloc, and
reaches nothing of the system.

`reference::Reference` is a separate bounded streaming interface for decoding
one character reference after the caller has consumed its ampersand. The
resident renderer uses this same decoder; the old resident reference scanner
has been removed. Named-reference lookup and numeric codepoint replacement
share the existing table and implementation.

A Reference contains at most 128 bytes, allocates nothing and retains no
source, clock, work meter or authority. It may be cloned as pure parser
progress. The caller owns source identity, ordered input, work/output admission
and final publication. One poll consumes at most one input scalar or emits
at most one output scalar. Resolution performs at most one table lookup over
at most 32 name bytes over at most 512 table entries per turn; suffix flushing emits one byte per turn.
Long numeric runs saturate the codepoint accumulator without retaining digits.
Unknown names flush their bounded literal prefix and leave following source
characters to the caller. A single reference takes linear work in its input
plus at most a fixed number of name-resolution and flush turns.

Names::Html uses the renderer's complete existing table. Names::Basic admits
only amp, lt, gt, quot, apos and nbsp with the same legacy flags. Names are
case-sensitive. Numeric references use the renderer's HTML replacement for
zero, surrogate/out-of-range values and C1 codepoints. The semicolon may be
omitted after numeric references or a legacy named reference. In Attribute
context, a missing-semicolon legacy name is not decoded when its following
character is ASCII alphanumeric or equals; Text preserves the renderer's
existing longest-legacy-prefix behavior.

The caller retains an unconsumed input/last pair. A consumed last scalar closes
input; pending reference output can be drained with None. A nonfinal None
requests input unless the decoder already has output to drain. Complete can
carry the final output scalar, which must be handled before completion; cached
Complete consumes and emits nothing. Input beyond the reference is left
unconsumed. State refusal is terminal and is not an alternative interpretation
of malformed source; malformed references are ordinary literal text or the
specified replacement character.

This reference interface does not tokenize tags or sanitize markup. Its caller
funds every decoder turn under its own original admission. No td-mta dependency
or capability is introduced by this interface.

## Bounded text extraction

`extract::Extractor` implements a streaming text heuristic, independently of the
resident renderer. It retains at most 256 bytes including its shared Reference,
allocates nothing and owns no source or admission authority. Each poll consumes
at most one input scalar and emits at most one output scalar. Work is linear in
source scalars plus the fixed reference-resolution overhead. Callers must fund
all turns, including suppressed text, reference resolution and EOF draining.
They retain an unconsumed input/last pair and handle any emitted scalar
before acting on its accompanying Complete status. Yield asks for another turn;
NeedInput asks for another scalar or explicit EOF. A consumed last scalar closes input; None drains remaining output.
Cached completion consumes and emits nothing. Diagnostics are passive and sticky.

The heuristic strips tags, comments and declarations. Head contents are
suppressed until a closing head tag or a body start; nested head starts do not
create a stack. Inside head, title content waits for its own raw closing name,
so a literal head end inside title cannot release suppression.
Script/style contents use ASCII-insensitive raw closing names followed by HTML
space, slash or greater-than; false prefixes do not end suppression. A slash
on a non-void start tag does not close head/script/style. This is not a DOM,
HTML tree-repair algorithm, renderer or sanitizer, and it performs no fetching,
CSS or script interpretation. Raw text may end at a closing tag inside a script
string, following markup rather than JavaScript quoting.

Ordinary text and alt/title values are emitted in source order. Attributes of
closing tags or suppressed head/script/style starts are ignored. Quoted and
unquoted values each receive a surrounding SP; ordinary attribute names and
values are not output. Duplicate alt/title attributes are all included. Tag
and attribute names are ASCII-insensitive, with fixed ten-byte name retention;
longer names are unknown without retaining their suffix. Inline/unknown tags
produce no separator. Start/end tags address, article, aside, blockquote, br,
div, dl, dt, dd, fieldset, figcaption, figure, footer, form, h1 through h6,
header, hr, li, main, nav, ol, p, pre, section, table, td, th, tr and ul produce
one SP outside suppressed content. No whitespace collapsing occurs here.

The shared Basic reference decoder handles text and attributes in their
respective contexts. Numeric replacement, legacy name prefixes and optional
semicolons follow its rules. Unknown names with no recognized legacy prefix
remain literal; amp/lt/gt/quot/apos/nbsp are the only recognized names. Emitted
NBSP becomes SP and literal NUL becomes U+FFFD with a malformed diagnostic. Decoded less-than and ampersand are text and never retokenized.

An ordinary less-than followed by no tag-opening character has not opened
markup; it is literal text, even though the heuristic reports its malformed
shape. Consuming malformed markup's remaining context applies after an actual
tag, closing-tag, declaration or comment opener. This distinction is the
boundary for the mail policy's bounded-context rule.
An invalid ordinary tag opener emits its less-than literally, leaves the
following scalar unconsumed and sets malformed_markup; a trailing less-than
at EOF is also preserved. Malformed closing openers and declarations consume
through the first greater-than, regardless of quotes. Comments end at two or
more hyphens followed by greater-than; abrupt initial greater-than, one initial
hyphen plus greater-than and --!> also end them, with malformed_markup.
Invalid tag/attribute syntax, including a missing separator after a quoted
value, and unterminated markup set the same sticky diagnostic. Partial visible
attribute values remain provisional output and receive their trailing
separator on EOF; other unfinished markup is suppressed. The diagnostic is
not a browser-conformance verdict: unknown elements and omitted ordinary end
tags do not themselves constitute errors. Unfinished suppressed head/raw-text
contexts do, except that body start closes head as stated above. Any internal
State refusal is terminal. A composing mail cursor must combine these
diagnostics with source decoding and original admission before publishing
output. Native mailbox composition and Mail advertisement remain separate.

## Resident rendering cost

The resident renderer's time and memory are linear in its input plus the
output it builds, which the budget below bounds, apart from three
bounded factors: each run of text and each piece of a wrapped line
reckons the tags around it, a stack of at most some two hundred (element
nesting is kept to 64, and an element adds at most three tags), a
superscript looks at most 4096 nodes ahead for its digits, and each tag
an element adds is looked up among the tag stacks seen so far in an
ordered map, whose logarithmic number of comparisons may each read a
link's or image's target.

A quote, list item, definition or heading renders its content once: each
of its lines is emitted once, with the prefix of every block enclosing it
composed in front of it as it is emitted, so nesting costs the prefixes
the output carries and no copy of a line per level. Rich output still
gives each enclosing prefix a span of its own on every line, each word of
a wrapped paragraph a span of its own, and each span every tag around
it, a link's or image's target in full, so rich output grows with nesting
depth and with tags around many spans. Plain output keeps no tags while
it renders, since only its text reaches the reader. Equal tag stacks
share an id, so whether text joins the span before it is decided without
comparing tags. A laid-out table cell renders into lines of its own,
which its row then copies side by side, so each of the at most four
levels of laid-out table copies its cells' lines once more. Preformatted
text keeps the column its line has reached for its tab stops.

Each rendering has two limits, `Limits`: the bytes of input it reads and
an output budget. `to_text` and `to_rich` read the whole input within
`OUTPUT_BUDGET`, 128 MiB; `to_text_within` and `to_rich_within` take a
reader's own, sized as below. The output budget is what plain and rich
rendering both spend: a span costs 64 bytes plus its text and, in rich
output, 32 bytes per tag plus a link's or image's target; a line costs
32 bytes plus its spans; a quote, list item, definition or heading costs,
as it opens, its prefixes' text and, in rich output, its tags. Each is
charged before it is built: text as it joins the line being gathered, a
block as it opens, and a finished line, with its prefixes, before any
span of it is made: a rule, a table's border, a link reference, a
laid-out table's row line before its cells' spans are copied into it (the
cells' own lines having been charged as they were made), and each line
of a word too long for the width, split one line at a time. Wrapping
gathers a line's words as pieces before the line is charged, and stops
once those pieces, at 64 bytes each plus their text, pass what the budget
has left, since that line could not be kept. So nothing is built past
the budget but the pieces of the one line being gathered, within what is
left and one word, and what is bounded by the input: its text, the
element tree, plain output's link list and the table of tag stacks seen.

When a charge does not fit, rendering stops. The output is then the lines
kept before that charge, trimmed of trailing blank lines as usual,
followed by one line, `CUT_NOTICE`, saying the rest of the document is
not shown: a single plain span, unwrapped at any width, in no output that
was not cut. The text being gathered when the charge failed is dropped,
and plain output's link references are not appended if they had not
begun. The notice's own cost is set aside from the budget before
rendering, so a cut output still fits it. A rendering within the budget
is therefore unchanged by it, and one past it returns a prefix of the
lines it would have returned and the notice; a single paragraph whose own
spans pass the budget contributes none of its lines, so the notice may
follow only the lines before it, or stand alone. When what the refused
charge was for would have added no line, the notice follows every line
the rendering without a budget has: a trailing blank line, which the
trim drops, or a trailing block that emits none, such as an empty list
item. A caller can tell a cut by the last line, though a document may
itself end with the notice's text.

An input longer than its limit is read to the limit, less a character
the limit splits, rendered as a whole document within the output budget,
and followed by the notice, once if the budget cut it too. What is kept
is then the rendering of the part read, not a prefix of the whole
document's: a table or paragraph the limit splits is laid out as what
was read of it.

Measured on a development host, release build: 2 MiB of one-letter
paragraphs rendered rich at width 0 peaks at some 140 MB flat and some
260 MB inside eight quotes or more, where the budget cuts it. The
costliest hostile shapes tried, plain and rich at widths 0 and 80, each
peak at 365 MB at most and take 0.8 s at most: 2 MiB of one-letter
paragraphs left open (`<p>x`) inside 62 quotes (364 MB; 357 MB inside 8,
278 MB in none, which nothing cuts), or list items (`<li>x`) inside 62
quotes (323 MB); 2 MiB of words inside a link with a 16 KiB target, in a
laid-out table cell or not; 62 quotes inside a link with an 8 MiB target;
alternating bold and italic words inside a 16 KiB link; a link with a
1 MiB target around 130,000 bold letters, 87,000 superscripts or 40,000
images; a 2 MiB preformatted run of bold letters; an 8 MiB table cell; a
2 MiB word with no break in a laid-out table of 64 columns, at width 1,
or inside 38 quotes and a list item (8 MiB there too); 2 MiB of empty
`<style>` elements, in any case, which are skipped to their closing tag
without a copy of the rest of the document (0.03 s). The budget bounds
what a rendering builds, not the memory a reader allows it: these peaks,
some 365 MB at most, are what a caller of `to_text` or `to_rich` with
2 MiB of input must leave room for.

A reader with less room sizes its limits by two terms, measured the same
way. The output term is at most 1.25 bytes of peak per byte of output
budget: the peak's growth from an 8 to a 128 MiB budget, on 2 MiB of the
shapes the budget cuts (short paragraphs in 8 or 62 quotes, a long word
in a 64-column table at width 80 or alone at width 1, a word inside 38
quotes, links with 16 KiB targets around words or a 1 MiB target around
images), was 1.0 to 1.25 times the budget's. The input term is the
element tree, built whole before rendering starts, which the budget does
not bound: at most some 100 bytes of peak per byte of input read, for
dense markup of one-letter elements (`<p>x`, 99 MB a MiB; `<li>x` or
`<tr><td>x`, 80; `<p>x</p>`, 50; `<br>`, 40), some 20 for ordinary
documents (Apache's and Jim Tcl's HTML manuals) and 2 to 3 for text
with little markup. So a rendering's peak is at most some 100 times its
input limit plus 1.25 times its output budget, beside the input the
caller holds; the terms overlap, so the sum overstates it. Measured worst
peaks, with the generated input of four times the limit included, each
of the shapes above tried at widths 0, 20 and 80, plain and rich:

| input limit | output budget | worst peak |
|---|---|---|
| 256 KiB | 6 MiB | 36 MB |
| 256 KiB | 8 MiB | 38 MB |
| 256 KiB | 16 MiB | 48 MB |
| 256 KiB | 32 MiB | 69 MB |
| 512 KiB | 6 MiB | 62 MB |
| 512 KiB | 8 MiB | 64 MB |
| 512 KiB | 16 MiB | 74 MB |
| 512 KiB | 32 MiB | 94 MB |
| 1 MiB | 8 MiB | 116 MB |
| 1 MiB | 16 MiB | 126 MB |
| 1 MiB | 32 MiB | 146 MB |

The worst shape at every pair is one-letter paragraphs left open
(`<p>x`) inside 62 quotes, whose tree is as dense as any and whose lines
each carry 62 marks.

An ordinary document spends at most some 11 bytes of budget per byte of
input at width 80, rich or plain: an 8 MiB budget rendered the 0.72 MiB of two
copies of Jim Tcl's manual whole, and a 16 MiB budget four (1.45 MiB),
but not eight. A reader whose memory cannot hold its largest input's tree
therefore has its input limit, not its budget, cut ordinary documents,
and a budget of some 11 times its input limit cuts only hostile ones.

## Document tree

The document API is a separate, bounded HTML parser for layout: td-web
renders through its tree (td-web/DESIGN.md §10). The resident renderer
and streaming extractor keep their existing parsers: `to_text`,
`to_rich` and both `_within` forms retain byte-identical output,
including malformed markup, invalid UTF-8, nesting and budget cutoffs,
and td-mail and td-news keep rendering through them. Moving them onto
the document tree is outside this contract. Building a new tree must
not silently change mail, news or agent rendering. The resident cost
figures above apply to those APIs, not to this tree.

### Parsing model

The algorithm reference is the [WHATWG HTML parsing chapter](https://html.spec.whatwg.org/multipage/parsing.html),
with [html5lib's tokenizer and tree-construction cases](https://github.com/html5lib/html5lib-tests)
as independent test examples. This is a documented subset, not a claim
of browser conformance. Input is decoded UTF-8 (`&str`); encoding sniffing
belongs to the caller. CRLF and lone CR become LF; an initial BOM is
ignored. NUL handling follows the tokenizer state and tree context.
The parser runs no script, and there is no `document.write`, network
access, speculative parser, custom-element callback, XML parser or
shadow DOM. The scripting flag is off by default, so `noscript` is
parsed as markup. A caller sets it on (`ParseOptions::scripting`) for a
page whose script will run (td-js/DESIGN.md, "Script execution"), so
`noscript` in head and body holds raw text as WHATWG has it; td-web's
own pages and every page whose script is off keep it off. The fragment
parser ("Fragment parsing", below) takes the same flag.

The tokenizer implements data, RCDATA, RAWTEXT, script data (including
escaped and double-escaped forms), PLAINTEXT, tag/end-tag and all attribute
states, comments including bogus and abruptly closed comments, DOCTYPE
including public/system identifiers and force-quirks, and foreign CDATA.
Character references use the complete WHATWG named-reference data,
including two-scalar replacements, longest matches and attribute-context
ambiguity, and numeric replacement rules. This table is separate from the
resident renderer's deliberately frozen reference vocabulary. Malformed
input recovers through the corresponding states; errors are counted,
without storing source strings per diagnostic. Processing instructions
use the historical HTML bogus-comment recovery, including in foreign
content; the newer processing-instruction nodes are outside this subset.

Tree construction supplies implied html/head/body elements, the initial,
before-html, before-head, in-head, in-head-noscript, after-head, in-body,
text, in-table, in-table-text, in-caption, in-column-group, in-table-body,
in-row, in-cell, in-template, after-body and after-after-body modes.
Scope checks, implied end tags, active-formatting reconstruction and the
adoption agency algorithm repair misnested formatting. The adoption
agency's outer loop is bounded to eight iterations as in the algorithm;
formatting duplicates use its three-entry rule. Table text is buffered
through the next non-character token: a non-whitespace run is foster
parented as a whole. Non-table tokens in table context use the same
foster-parent insertion location. The historical in-select and
in-select-in-table modes are retained for ordinary select/option markup;
customizable select parsing is outside this subset.

Template elements own a detached DocumentFragment containing their
contents, with a template insertion-mode stack and formatting marker.
The fragment has no parent and is not among the template's ordinary
children. There is no template instantiation. Frameset construction is
excluded: frameset/frame start and end tags are ignored, their other
contents processed using the current mode; no in-frameset,
after-frameset or after-after-frameset mode is advertised.

Integration-point status is cached when the immutable element is built;
text scanning never looks up the same encoding attribute per character.
SVG and MathML elements retain namespaces, attributes and text, with
foreign self-closing tags and CDATA. HTML integration points and MathML
text integration points switch back to HTML token handling; HTML breakout
tags leave foreign content. SVG element/attribute case adjustments and
foreign xlink/xml/xmlns attribute namespaces are retained. These are tree
semantics only: there is no SVG/MathML renderer, geometry, resource loading
or XML well-formedness check. Unknown HTML elements remain elements.

### API and ownership

`document::parse(&str)` and `parse_with_limits(&str, ParseLimits)` return
`Result<Document, ParseError>`; `parse_with_options` is `parse_spent`
(below) with `ParseOptions`, the scripting flag. A refusal returns no
partial tree. Nodes are arena-indexed by opaque `NodeId`; no Rc or
recursive node ownership escapes parsing. The only write on Document
is nonce hiding before exposure. A mutable document edits a tree under
its own type ("Mutable document", below).
`Document::node` validates an id, its generation included, and returns
an immutable node. IDs are local to their document, not global identity.
The document owns all names, attributes and text and does not borrow the
input. `parse_with_budget(input, limits, &Budget)` shares the caller's
byte budget, and `parse_spent` is it with the work steps spent, parsed or
refused: a step is charged before the work it pays for, so a refusal's
steps are those taken, never past `ParseLimits::work`, and a caller
holding several documents to one work budget charges each what it
cost; every node array, attribute array, string, parser stack and
name-pool entry retains admission. `Document::budget` borrows that same
identity. The convenience entry points create a root capped at
MAX_TREE_BYTES plus budget metadata, with unlimited reservation attempts.
Standalone tokenization does the same. Budget-taking entry points use the
caller budget's reservation policy. ParseLimits.bytes remains the
separate cumulative work/storage admission below, even when lowered.
The tree builder reuses one consumed tag's buffers and at most eight small
attribute scratch pairs (each buffer at most 1024 bytes); cached capacity
stays charged until released. External tokenizer clients retain their own
tokens. Ordinary in-body text without formatting repair transfers its token
backing directly into the node arena; scalar work and cumulative byte
charges remain unchanged. Normalized ASCII runs in names and attribute
values batch the same scalar transitions and admission, with special bytes
and non-ASCII input retaining the scalar path.
Allocation refusal returns `Allocation`; byte-budget or layout overflow
returns `Bytes`, with no partial document. Dropping failed parsing returns
all its live storage admission.

Element and attribute names are immutable budgeted shared strings,
interned within one parse. Lookup comparisons and sorted-pool insertions
charge work. Names retain their control blocks after the parser pool drops;
shared names charge once. The rare doctype record lives in one budgeted
shared allocation, so its optional strings do not enlarge every arena node. Other nested strings use BudgetString, arrays
use BudgetVec, and no infallible Clone or uncharged mutable collection
escapes. Public borrowed string and slice access remains available. Iteration in document order follows links, not allocation order:
repair may move a node or allocate an ancestor after its descendants.

Node kinds are Document, DocumentFragment, Element, Text, Comment and
Doctype. Elements expose their local name, namespace (HTML, SVG or
MathML), attributes and optional template-content id. An attribute has a
local name, optional fixed `AttributePrefix` and namespace (none, XML, XMLNS or XLink),
and value; duplicate token attributes keep the first. Text and comment
nodes own their contents. Doctypes retain name, optional public/system
identifiers and force-quirks; the document reports its quirks mode.
Nodes expose parent, first/last child and previous/next sibling ids;
children are iterated without copying a vector. Invalid ids return None.
Text nodes coalesce with the adjacent text at the insertion location.

The tokenizer remembers whether it discarded any duplicate attribute
on a start tag. The element keeps this bit through repair and snapshots.
`Element::script_nonce` implements the HTML script check from CSP3,
"Is element nonceable?". It returns a nonempty nonce only on an HTML
script without duplicate attributes or an ASCII case-insensitive
`<script` or `<style` substring in any attribute name or decoded
value. The caller checks the nonce against its policy and separately
decides which scripts to admit.

After these checks and before exposing a tree to page code, the caller
can use `Document::hide_nonces`. It clears unqualified nonce attribute
values on every HTML and SVG element, including in detached template
contents. The attribute stays present. The pass visits each arena
slot and attribute at most once. On a dense document it allocates
nothing and keeps existing string capacities and charges. Neither operation runs during parsing.

`html5::Tokenizer` is an incremental token iterator over a bounded `&str`,
with explicit text-mode and foreign-CDATA controls for the tree builder.
It emits owned tags, text, comments and doctypes. `Tokenizer::with_budget`
accepts a shared byte budget; retained tokens keep their own admission. It does not guess a
context from a start tag: only the builder knows whether that start tag
was accepted. EOF and terminal refusal remain terminal on repeated calls.
Callers retaining every token must budget that retained storage themselves.

### Mutable document

`document::mutable::MutableDocument::new(document, limits)` takes a
parsed document, or a snapshot, to edit for td-web's script
(td-js/DESIGN.md, "The mutable tree"), in the budget the document was
made in and under the limits given, clamped as a parse's; it refuses
one already past them. Its counts are live: the nodes allocated now,
attached or not, against `limits.nodes`; their attributes against
`limits.attributes`; and their charge in the parse's model
(`NODE_CHARGE` a node, `ATTRIBUTE_CHARGE` an attribute, `BYTE_CHARGE`
a byte of each name, value, text, comment and doctype string) against
`limits.bytes`. A freed node, a removed attribute and a replaced string
leave the counts as their storage returns its td-alloc charge, so a
page that changes for hours is held to what it holds, not to all it
ever made. `MAX_ATTRIBUTES_PER_TAG`, `MAX_NAME_BYTES` and
`MAX_ATTRIBUTE_BYTES` bound each edit, and each node of a document
taken, as they bound a parse; an attribute's name is bounded as markup
writes it, a prefix included. An operation's work is charged to its
caller's `Fuel` (a task's fuel), not to the parse's cumulative
`MAX_WORK`: a step a node it visits (ancestors, children, the subtree a
depth check walks, the nodes it moves), a step an attribute it looks at
and a byte of the name it compares there, a step an attribute a
removal shifts, and a byte it copies, all paid before it changes
anything, and a copy's bytes after the checks that need no walk, so a
refusal those make costs a step. Two calls take no fuel, as they are not
script's: `free`, the collector's, whose walk of a node's children
orphans each child once in a sweep, and `snapshot`, the rendering
update's, bounded by the document's own limits.

The rendered text fragment for `set_inner_text` is private. CRLF,
CR and LF each produce one HTML br. Other nonempty runs form literal
text nodes. Only the final replacement queues a record. A refusal
restores any slots borrowed while making the fragment.

A page uses `MutableDocument::for_script`. It keeps the name, value,
live byte and fuel bounds, and any tighter counts a caller specified.
The default attribute counts apply to start tags and parsed trees,
including each fragment parse. They do not limit how many attributes
the page may add one at a time. Each edit still spends fuel on the
attributes it inspects or shifts. A shadow projection reopens its
private copy with the same live limits.

A script's `copy_subtree` admits the selected nodes before building
a detached copy. This includes each deep template contents tree.
The caller can refuse a node or clear its value, checked state and
children. Nonces never copy. Each element starts as a fresh
`create_element` before receiving its independent attributes.
The operation queues no records and returns the source and new
identities for the binding. It checks live counts and spends fuel
for nodes, attributes and bytes. Refusal restores any borrowed slots.
The copy plan counts document bytes before building. Excess live
bytes give `Bytes`, while exhaustion of its allocation budget gives
`Allocation`.

Its operations are the DOM's ([DOM standard](https://dom.spec.whatwg.org/),
"Mutation algorithms"): `insert_before` and `append_child` (pre-insert),
`remove_child`, `replace_child`, `replace_children` (pre-insertion
validity before null, then "replace all", which `textContent`,
`innerHTML` and `innerText` use too), `set_attribute` and
`remove_attribute` by qualified name (case folding and name validity are the caller's, as
the bindings know the document's kind), `set_data` on text and
comments, and `create_element` (an HTML `template` made with its
contents fragment, whose host it is), `create_text`, `create_comment`
and `create_fragment`. Each checks the DOM's hierarchy rules first,
pre-insertion validity with its host-including ancestors through a
template's contents and replace's own rules, and refuses with
`MutationError::HierarchyRequest` or `NotFound`, which td-js-web
reports as `HierarchyRequestError` and `NotFoundError`. Every refusal,
a limit's, the fuel's or td-alloc's included, leaves the document, its
counts and its records as they were. An edit that would take any node
past `limits.depth` (`MAX_DEPTH`, 256) is refused with `Depth`, which
td-js-web reports as `HierarchyRequestError`, never flattened, as a
parse past it is (a documented departure: browsers nest deeper). Depth
counts a node's ancestors up to its own root, attached or not, as a
parse counts a template's contents. Unlike a parse, whose open
elements bound templates nested in each other's contents, edits can
chain a template into another's contents without that depth bound, so
a reader descending through `template_contents` bounds its own descent.
Adjacent text nodes are not coalesced, as the DOM does not coalesce
them.

A `NodeId` packs its slot's index (18 bits, enough for `MAX_NODES`)
under a 14-bit generation, so an id stays four bytes and a parse's ids,
all generation 0, keep their values. Freeing a node advances its slot's
generation; freed slots are reused oldest first, and one freed at
`MAX_GENERATION` (16,382), whose next generation would not fit, is
retired, never reused. So an id kept past its node names nothing and
`node` returns `None`, never the node that reuses the slot. Live, free
and retired slots together never pass `MAX_NODES`: with slots reused in
turn, a page frees on the order of four billion nodes before retired
slots refuse a new one. A document taken from a snapshot lists its free
slots in slot order. A node removed stays allocated while its holder
(td-js-web's collector) keeps it; `free` is that holder's call: it
unlinks the node without a record and leaves its children parentless,
never freeing them with it, as dropping the document is not recursive
either. The document node is never freed.

A caller keeping an index over the live tree marks the nodes it reads
with `watch`; `watched_edit` then says whether any edit since the last
`unwatch` changed a watched node's child list (every insertion, removal,
move, replacement and `free`, at the one place each unlinks or links a
node) or made one of its text children empty or not. Attribute edits,
other text edits and edits elsewhere, in detached trees among them, do
not. The mark is a live slot's free-list link, which it has no other use
for, so it takes no storage. `moves` counts every node linked or
unlinked, for what holds no watch. `template_of` names the template
whose contents a fragment is.
Each tree edit queues the DOM's records ("Queuing a mutation record")
for the caller to drain, in "insert"'s and "replace"'s own order: a
childList record with its target, the nodes added and removed and the
previous and next sibling, a node moved recorded leaving its old parent
first (in "replace", before the child it replaces leaves, so a node
replacing itself is recorded leaving and then arriving, removing none)
and a fragment's children leaving it; an attributes record with the
attribute's local name, namespace and old value, none for one added; a
characterData record with the old data, moved out of the tree rather
than copied. Records are charged to the document's budget, which
td-web makes its page's script budget, until drained (`clear_records`);
a drain keeps the queue's storage only up to a small queue's (64
records, 256 node ids), so a burst's growth returns to the budget.
A record past `MAX_RECORDS` (65,536), whose nodes would take the queue
past `MAX_RECORD_NODES` (524,288), or whose old value would take the
old values it holds past `MAX_RECORD_BYTES` (16 MiB), is dropped, as is
every one after it until the queue is drained, and `dropped_records`
counts them, so a task's rendering update can take the tree as wholly
changed (td-js/DESIGN.md, "The mutable tree"). A record to be dropped
takes no storage. The budget itself can still refuse an edit whose
record it cannot hold, with `Bytes`.

The parsed, immutable `Document` stays the type every reader takes:
`snapshot(&Budget)` copies the live tree into one holding the same ids,
its strings copied into the caller's budget and its names and doctypes,
which no edit changes, shared. A freed or retired slot stays in it as a
vacant one `node` and `nodes` skip and `len` counts, and its
`charged_bytes` is the live charge and its `work` 0. `document()`
borrows the live tree as a `Document` until the next edit. An id is
local to a mutable document and the snapshots copied from it.

An HTML anchor created by an edit or fragment, or whose href,
target or rel was set or removed, keeps an edit bit. The binding
calls `mark_base_edited` when a different base can govern links.
`Document::edited_link` reports either bit. They survive repeated
edits, movement, projection and publication. Ordinary markup cannot
set or clear them, and freed slots pass no bits to their next user.

`snapshot_over(memory, previous)` starts or updates a sequence of
immutable snapshots. It copies the generation words on every update.
Each 64-slot block with identical nodes and links can share storage
with the corresponding block of the previous snapshot on that same
budget. Interned names and doctypes must have the very same handles,
so no other document's charges survive by matching text. The test
compares all node data, including the last block's length, independent
of mutation records. No block references a prior
document. Sharing cannot keep an old chain of documents alive.

A mutable document can create a hosted fragment for an element.
It has no ordinary parent. Host-including ancestor checks still
reject inserting the host or its ancestors into that fragment.
The caller keeps these ownership pairs through collection. For
rendering, snapshot_with_fragments projects the selected pairs onto
a new dense copy, replacing each host's children with its fragment
contents. Ordinary replacement rules, depth, fuel and allocation
limits apply. Clear the light children of all hosts before attaching
any fragments. Keep the caller's light-tree base and mark projected
slots with a nonzero scope per root (at most 255 per projection) so
page-level routing can enforce tree boundaries. The result
is read-only and cannot be reopened for editing. A refusal discards
only the private copy.

An ordinary parse and a mutable document always use dense slots.
Taking a shared publication for editing or calling `hide_nonces` on
one first copies its blocks to dense slots on its own budget. A
refused copy leaves all published blocks unchanged.

To come: form controls' state (a value and its dirty flag,
checkedness, selectedness, the files chosen) becomes the document's
too.

### Fragment parsing

`MutableDocument::parse_fragment(context, markup, options, fuel)` runs
WHATWG's fragment parsing algorithm ("Parsing HTML fragments") for the
element `context`, and `set_inner_html` is the `innerHTML` setter over
it. The parse takes the algorithm's steps: the context's document's
quirks mode; the tokenizer state the context's contents use (RCDATA
for `title` and `textarea`; RAWTEXT for `style`, `xmp`, `iframe`,
`noembed`, `noframes` and, with the scripting flag on, `noscript`;
script data for `script`; PLAINTEXT for `plaintext`; data otherwise,
the names HTML elements' only), no end tag being appropriate until a
start tag is emitted; a root `html` element alone on the stack of open
elements; "in template" pushed for a `template` context; the insertion
mode reset with the context standing for the root; and the form
element pointer set when the context or an ancestor, straight up its
parents and not through a template's host, is a `form`. While only the
root is open the context is the adjusted current node, so an SVG or
MathML context parses its tokens as foreign content and an integration
point's as HTML, CDATA sections open from the first token, and a
foreign end tag reaching the topmost open element is ignored. A
template element counts as open only when its own template insertion
mode was pushed after the context's. `</html>` in "after body" is
ignored, so a comment after it stays in the result. A `frameset`
context parses as "in body", frameset being excluded. HTML takes the
fragment parser's scripting flag from the context's document, so the
caller passes the flag that document was parsed with: td-js-web its
page's. The markup is a string, not bytes decoded, so a leading U+FEFF
is its first character, kept as text, where a document's input ignores
an initial one ("Parsing model").

The parse runs in the document's budget under the document's limits,
as a parse of its own with a parse's cumulative bounds, its work
capped at and charged to the caller's fuel; markup past
`limits.input` is refused with `Input`. Its result, the root's
children and the template contents below them, is then counted, a
step a node, against the document's live counts with the fragment
holding it, and refused with `Depth` if its deepest node would land
past `limits.depth`; only then is anything made, a node and its
strings moved from the parse's arena into a slot of the document's,
never copied. `parse_fragment` returns that fragment in no tree,
queuing no record, for `insertAdjacentHTML` and its kin to insert with
the operations above. `set_inner_html` replaces every child of the
context, or of a template's contents for a template, by one
`replace_children` ("replace all": a record of the fragment's children
leaving it, then the context's), and frees the emptied fragment. That
first record, which the DOM queues though no observer can be on a
fragment never exposed, names the freed id, so the holder skips it; it
counts toward the record bounds like any, and one dropped there makes
the rendering update take the tree as wholly changed. The
old children stay allocated, parentless, for their holder to free. A
refusal at any step, a limit's, the fuel's, td-alloc's or the
replacement's own, leaves the tree, its counts, its records and its
free list as they were: what was made before the replacement refused
is undone, its reused slots back at the head of the free list at their
generations, so the next node made takes the id it would have. A
template whose contents were freed takes no inner HTML (`State`).
`set_inner_html` spends a step before its own checks, so that refusal,
a stale context's (`Stale`) and one that is no element's (`Kind`)
each cost one, as an edit's constant checks do.

### Admission and work bounds

`html5::ParseLimits` lets callers lower each of the following ceilings;
values above a ceiling are clamped, zero is a valid restrictive limit.
All arithmetic used in admission is checked or saturating. Refusal names
its limit. Budgets are charged before allocating or extending the item
which would exceed them, including discarded duplicate attributes,
formatting clones and implicit elements. Within a parse they are
cumulative, never refunded after a node is moved or parsing drops a
temporary token; a mutable document counts them live ("Mutable
document").

| Constant | Ceiling | What it bounds |
|---|---:|---|
| `MAX_INPUT_BYTES` | 4 MiB | UTF-8 input before preprocessing/allocation |
| `MAX_NODES` | 262,144 | All arena nodes, including document, fragments and repair clones |
| `MAX_ATTRIBUTES` | 524,288 | Token attributes and attributes copied into tree/repair nodes |
| `MAX_TREE_BYTES` | 128 MiB | Cumulative allocation charge described below |
| `MAX_DEPTH` | 256 | Open elements and final parent-chain depth, fragment roots included |
| `MAX_ATTRIBUTES_PER_TAG` | 256 | Attributes encountered on one tag (duplicates included), and attributes retained on one parsed element |
| `MAX_NAME_BYTES` | 1,024 | Tag, attribute and doctype names after preprocessing |
| `MAX_ATTRIBUTE_BYTES` | 1 MiB | Each decoded attribute value |
| `MAX_WORK` | 64 million | Tokenizer scalar transitions plus tree traversal/repair steps |
| `MAX_ADOPTION_PASSES` | 8 | Adoption-agency outer iterations per end tag |
| `MAX_FORMATTING_DUPLICATES` | 3 | Identical active formatting entries after the last marker |

The cumulative allocation charge is `NODE_CHARGE` (twice the node
record size) per arena node, `ATTRIBUTE_CHARGE` (twice the document
attribute record size) per token or copied attribute, and
`BYTE_CHARGE` (2 bytes) per byte appended to owned strings. Token text,
comments, names and doctype identifiers use that same string charge;
moving a token's string into a node costs no second string charge.
Attribute prefixes use a fixed enum rather than separately allocated strings.
Attribute and node capacity estimates use their fixed charges,
parser stacks the depth/node ceilings. Separately, td-alloc admits exact
requested layouts, including capacity, shared control blocks, parser
scratch and overlapping growth, against the supplied live byte budget. The byte charge allows ordinary
geometric string capacity growth; it is an admission model, not a promise
about the allocator's metadata or the caller's retained source. Text and
comment lengths need no independent ceiling beyond input, work and bytes.
Tree edits that increase depth check the moved subtree as well as the
insertion point. Parent links must remain acyclic on every successful
return; exceeding depth is a refusal, never silent flattening.

The tokenizer consumes input monotonically; reconsume/state transitions
and entity scans cost work too. Tree scans (scope, formatting, ancestors,
reparented descendants) cost work per visited entry. A formatting
element cloned, as each paragraph after an unclosed `<b>` reconstructs
it, costs a step a byte of its name and attributes and `CLONE_STEPS`
(16) an attribute, for its strings' allocations and their frees: one
step an attribute under-counted a clone about tenfold against the
tokenizer's steps. There is no unbounded
recursive call chain or recursive destruction. Limits bound hostile input
independently of how forgiving HTML recovery is. Parse-time and retained
memory measurements on real pages supplement, rather than replace, these
admission rules.

### Styling boundary

A separate `no_std` `td-dom` crate depends on `td-html` and `td-css` and
owns the adapter described in [td-dom/DESIGN.md](../td-dom/DESIGN.md).
td-html has no CSS dependency; existing consumers gain
no CSS closure. The adapter borrows an immutable Document and exposes
HTML elements through `td_css::Element`, with element-only parent, child
and sibling traversal and text-child detection excluding comments.
Foreign elements and template fragments do not become HTML selector
subjects or leak their descendants into that tree. Structural selectors
observe this projection, so an element with only foreign children is empty.
Navigation and direct-text presence are indexed once under td-dom's own
node, byte and traversal ceilings; CSS callbacks do not scan comments.
HTML a/area elements
with href are links. Caller-supplied hover/focus/checked state remains
stable during a cascade; visited history is never exposed.

An end-to-end test parses a document and computes parents before children,
using td-css's HTML user-agent sheet, an author sheet, inline styles and
inherited values. td-web consumes this adapter through td-layout
(td-web/DESIGN.md §10), which chooses when to compute styles and
retains only the computed values it needs; the adapter does not cache
every property on every node.

### Test contract and work order

Before any implementation, a frozen copy of the current resident renderer
is compared byte-for-byte against the working crate over deterministic
malformed/generated documents, depth edges, references, invalid UTF-8,
plain/rich output, widths and input/output limits, plus real pages. Run
that scratch differential at every commit. Its baseline and downloaded
pages are not committed. New small tests are original Rust fixtures
adapted from named html5lib cases, with WHATWG section references; no test
suite is vendored. Tokenizer expectations include duplicates, EOF in each
state family, references in text/attributes, raw-text closing prefixes,
script escapes, comments, doctypes and CDATA. Tree tests report case counts
by insertion mode and explicitly identify excluded frameset and newer
customizable-select/processing-instruction cases.

Each configurable bound has below/at/above tests; fixed algorithm bounds
have fixtures exercising the boundary. Tree tests assert bidirectional
links, unique reachability, namespace handling, formatting repair,
foster parenting and template isolation. Mutable-document tests cite
the DOM standard's step for each edit, record and hierarchy refusal,
check that every refusal leaves the document as it was, and run seeded
random edits, inner HTML replacements among them, against a model of
each parent's children, holding the links, depth and live counts
against a recount after every step. Fragment tests cite the fragment
algorithm's step each case holds, covering every context tokenizer
state, template, table, select, html and foreign contexts, the form
pointer and the scripting flag, and step fuel and td-alloc's budget up
from too little, every refusal leaving the document, its free list
included, as it was.
Real-page measurements use the
eight sites named in td-css/DESIGN.md, with page capture identity, node
and attribute counts, parse-plus-cascade time and peak process memory.

The independently landable work is: (1) this contract and renderer
baseline; (2) tokenizer and references; (3) document tree and mode
fixtures; (4) td-dom adapter and whole-page measurements. A renderer
migration is deferred and requires its own deliberate compatibility
proposal; it is not a fifth implementation step in this workstream.

### Tree-construction coverage

The immutable arena API exposes `Document::root`, checked `node`, `children`
and allocation-order `nodes`, plus `quirks_mode`, `work`, `charged_bytes`
and `errors`. `NodeId::index` is a document-local index for callers' tables,
and `NodeId::generation` its slot's generation, 0 for a parse's.
`Document::errors` combines tokenizer diagnostics with the tree builder's
reported recoveries; it is not a full WHATWG error-code or location oracle.
Element prefixes and namespaces are enums; ordinary attributes have no
namespace. Repeated html/body tags cannot grow an element past the
per-element attribute bound, even when every individual tag fits.

The scratch tree oracle compares full tree shapes against html5lib-tests
revision `9329e64694e7835d0dcff9811e22856ef6ad16f9`. Of 1,488 document
cases run with the scripting flag off, 1,462 match. Twenty-five exercise
newer select-content rules excluded above; one intentionally exceeds
`MAX_NAME_BYTES`. The 104 frameset cases are excluded before running.
The eight scripting-enabled cases match with the flag on, and the cases
that name no flag match with it on as they do with it off. Of the 192
fragment cases, each run through `set_inner_html` on a context element
made in a no-quirks document, 186 match: three exercise frameset and
three the newer select-content rules. Raw fixture bytes preserve CR
and trailing input newlines. The suite and its generated harness are
not shipped.

Passing document cases (fragment cases not among them) that visit each
insertion mode are listed below; one case may visit several modes. The
mode instrumentation is scratch-only.
These counts describe tested tree shapes, not exhaustive algorithm or
parse-error conformance. Original small Rust fixtures hold the repair,
foreign-content and template contracts in the crate, beside generated
link-invariant tests and resource edges.

| Insertion mode | Passing cases |
|---|---:|
| Initial / before html / before head / in head / after head / in body (each) | 1,462 |
| In head noscript | 26 |
| Text | 310 |
| In table | 223 |
| In table text | 45 |
| In caption | 21 |
| In column group | 27 |
| In table body | 132 |
| In row | 128 |
| In cell | 97 |
| In select | 37 |
| In select in table | 22 |
| In template | 105 |
| After body | 54 |
| After after body | 76 |

The frameset modes are excluded, and the historical select modes are
intentional. Template contents are separate fragment roots. The tree
destructor drops a flat
arena, including detached formatting nodes, without following child links.
