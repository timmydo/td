# td-js

**Status.** The engine runs scripts and module graphs. The browser
runs scripts by default in isolated site processes. Start td-web
with `--no-script` to disable scripting for the run. "Process model"
describes the browser integration.
td-js-web/DESIGN.md owns the binding surface and td-web/DESIGN.md
§10, "Page scripts", owns browser admission and scheduling.

The interpreter includes classes, generators, async iteration, promises
and modules with top-level await. The library includes Date, RegExp,
BigInt, typed arrays, DataView, weak references and finalizers. See
"Testing" and the pinned test262 expectations for compatibility
limits. "Stages" describes the longer plan.

td-js is an interpreter for the scripted web, written by td in safe
Rust, so that td-web (td-web/DESIGN.md) can run a page's script without
any engine td did not write. Firefox remains the default desktop browser
(td-web/DESIGN.md §7).

## Scope

The language is ECMAScript 2024 with the web-compatibility parts of its
Annex B (the `__proto__` accessor and literal property, HTML-like
comments, legacy octal literals and escapes outside strict code,
`escape`, `unescape`, the string HTML methods, `RegExp`'s legacy
syntax, block-level functions in sloppy code, `getYear` and its kin), as
the person decided (2026-12-12). Left out at first, each a later
amendment: `Intl`; `SharedArrayBuffer` and `Atomics`; `Temporal`;
decorators; proper tail calls, which no browser but one ships. The
`toLocale*` methods answer as en-US does, fixed, whatever the person's
locale; `localeCompare` compares by code points, since without
collation data there is no locale order (a documented departure). A
browser host can install the limited `Intl` formatters described in
td-js-web/DESIGN.md, including Spanish calendar output. The bare
engine still omits `Intl`. Neither carries a locale database.

**An interpreter, never a JIT.** td-web never asks for writable and
executable memory, never maps a file executable and never loads native
code at run time (td-web/DESIGN.md §2, "No executable memory"); td-js
keeps that whole. Source is compiled at run time to td-js bytecode,
`eval`, `new Function` and a module fetched later included, and the
bytecode is data the interpreter reads, never code the processor
executes. A JIT, or any machine code generated at run time, is out of
scope, now and later.

## Crates

Four standalone `td-*` roster crates (AGENTS.md "Rust code"), each
`#![forbid(unsafe_code)]`, `no_std` outside tests over td-std and
td-alloc (td-std/DESIGN.md, td-alloc/DESIGN.md), with no external
dependency and no production panic, unchecked indexing or unbounded
input:

- **`td-js`**, the engine: lexer, parser, a register bytecode compiler
  and its validator, the interpreter with its fuel, deadline and cancel
  checks, the collector, and the language's built-in library. What it
  needs of the system it takes through its host trait ("The host"). It
  depends on td-ecma-regex, td-unicode, td-math (the `Math` functions,
  so their results never depend on a platform library), td-calendar
  (`Date`'s Gregorian arithmetic, shared with td-civil) and td-nfc
  (the engine `normalize` runs, "Unicode tables"). td-math provides
  the arithmetic,
  trigonometric, hyperbolic, exponential and logarithmic functions
  (td-math/DESIGN.md).
- **`td-ecma-regex`**: ECMAScript regular expressions ("Regular
  expressions"). td-js builds `RegExp` on it, and td-page checks a form
  control's `pattern` through it (td-web/DESIGN.md §10, "Form
  controls"); beyond td-std and td-alloc it depends on td-unicode
  alone.
- **`td-js-web`**: the web platform's bindings over td-js ("Web
  bindings"): the DOM over td-html's mutable document, the CSSOM parts
  over td-css, `URL` over td-url, events, timers and the HTML event
  loop's data structures with time the caller supplies, and fetch,
  cookies, storage and navigation through a host trait td-web
  implements, which also computes SHA-256, SHA-384 and SHA-512
  digests for Content Security Policy.
- **`td-unicode`**: shared Unicode 17.0.0 tables. It supplies td-mime’s
  normalization and simple lowercase tables and td-js’s identifier,
  whitespace, case and normalization tables. It also supplies the
  regular expression properties for td-ecma-regex (td-mime/UNICODE.md,
  "Shared tables").

These crates add no syscalls. The browser supplies the host and
the [site launcher](../td-web-content/DESIGN.md) stacks its
computation filter under the browser's allowlist
(applications/jail.md, "Per-application allowlists"). The libraries'
storage is td-alloc's, budgeted, and the allocation guard's inventory
(td-alloc/DESIGN.md, "Adoption and enforcement") records no debt for
their production sources, which allocate through td-alloc alone: td-js
is one of the guard's budget-only crates, which name neither `std` nor
`alloc` and whose calls of alloc's slice and `str` methods are
counted, so its methods take the names the language gives them.
A dependency joins td-js's manifest with the stage that first needs it:
the lexer needs only `core`; the parser's tree and stacks are
td-alloc's budgeted vectors, and td-js names no heap type of its own,
so td-std comes in through td-alloc alone; td-math joined with the
interpreter, whose `**` is its `pow`.

## Lexer

The lexer takes the source as UTF-8 bytes, at most `MAX_SOURCE`,
refusing anything else before the first token, and gives one token per
call: what it is, its byte span, and whether a line terminator came
before it, bare or inside a multi-line comment, which automatic
semicolon insertion reads. It holds ECMA-262 §12 and the lexical part
of Annex B: HTML-like comments in scripts but not modules, legacy octal
literals and escapes and `\8` and `\9` outside strict code, and a
hashbang line where a script or module may begin with one. An
HTML-like close comment, `-->`, is a comment only after a line
terminator, as B.1.1's grammar has it, so never on a script's first
line.

A dynamic source enters as UTF-16. The lexer sees a three-byte
replacement for each lone surrogate, with its byte offset and original
unit recorded separately. Literal and template cooking consult that
table. The retained function source uses three-byte surrogate encodings
at those offsets. The external script entry still requires UTF-8.

The goal symbol is the caller's: each call says whether a `/` may begin
a regular expression and whether a `}` closes a template substitution,
as §12 has the syntactic grammar decide, and a checkpoint lets the
parser lex the same text again under another goal. A regular
expression's flags are checked there; its pattern is td-ecma-regex's.

Nothing is allocated. A token reports the length in UTF-16 code units
of its value (a name's, a string's, a template piece's cooked and raw
values), and the caller has the value written into a buffer it sized
from that length, so a value is decoded only when the parser keeps it.
A numeric literal's value comes with its token: a decimal one from
`core`'s correctly rounded parser, through a fixed buffer holding 800
significant digits and one sticky digit for the rest, which rounds as
the whole literal would since no halfway point between two doubles has
more than 768; one in radix 2, 8 or 16 rounded from its leading bits,
ties to even. A BigInt token records its radix and span. A template piece with an escape that has no cooked
value reports that escape, for the parser to refuse unless the template
is tagged. Strict code's refusals come from the lexer once the parser
has said the code is strict, and a string token keeps its first legacy
escape, so a "use strict" directive after it can still refuse it.

Errors are values with spans, and after one the lexer has moved past
what it refused: a whole string or name holding a refused escape or
character, a whole run of regular expression flags, the whole name
after a number (one beginning with `n` included, where the number
takes no BigInt suffix), and a lone `n` on such a number. It never
recurses, and a token costs time linear in its length.

Identifiers use Unicode 17 ID_Start and ID_Continue together with the
grammar's dollar sign, underscore and continuation joiners. Raw and
escaped characters receive the same checks and cook into UTF-16 without
normalization. This includes supplementary code points written with a
braced escape. An invalid escape or a character that cannot begin any
token is a syntax error. White space is tab, vertical tab, form feed,
U+FEFF and the seventeen Zs space separators.

## Parser

The parser takes a Script (§16.1) of the core subset and gives a syntax
tree: every statement of §14;
ordinary, generator, async and async generator function declarations,
expressions and methods, ordinary and async arrows with either body,
and getters and setters in object literals, each with parameters including
defaults and rest, and a trailing comma where allowed; class declarations and expressions (§15.7) with methods,
fields and static blocks, private names and `super`; `var`, `let` and
`const`; array and object destructuring in declarations, assignments,
parameters, loops and catch clauses; template literals, tagged or
not; array literals
with holes, spread in arrays and argument lists, object literals with
spread and identifier, string, numeric, BigInt
and computed keys and shorthand properties; every operator of §13 at
its precedence, optional chains and `new.target` among them; and the
directive prologues that make code strict. BigInt literals keep the radix prefix and digits without separators.
The lexer checks each regular expression's flags. Parsing compiles
the pattern with td-ecma-regex for §13.2.7.2 early errors, even inside
unreachable code. A literal has a compilation work allowance of
64 steps per UTF-16 unit plus 64 steps.

The tree indexes nodes in reusable blocks of 1,024. The first block
grows on demand, so a small tree can stay small. Clearing and walking
a tree visit only blocks used by that parse. A node has a kind and a
byte span covering its whole source text for error messages and
`Function.prototype.toString`. Children are named by a flat index.
A list of them is a run in one shared array. Names and cooked values are
UTF-16 code units in one pool. Names are interned: equal names are one
atom, found through a table hashed by SipHash-1-3 (over the names'
UTF-16LE bytes) under a key the caller must supply from the host's
random bits ("Determinism"), so a page cannot choose names that
collide; the options have no default key. The tree keeps every
parenthesis as a node, which early errors read and the compiler looks
through, and marks each function and the script strict or not. The
tree and the parser's working stacks are the caller's, made from a
td-alloc budget and reused across parses; a refused growth is an
`OutOfMemory` error, never a panic, and an invariant of the parser
found broken is an `Internal` error, which the host takes as an engine
fault ("Bounded work"), never a SyntaxError script could catch.
Clearing them for the next parse costs what the last parse built: a
name table grown past what its names needed is let go.

It never recurses. Each production recursive descent would call is a
step the parser's loop starts, and what it would do on return is a
frame on an explicit stack, resumed with the child's result; binary
operators are reduced over a stack of their own by precedence, so a
long chain of them, a long member or call chain, and any list are
iterated. `MAX_NESTING` counts what nests: every kind of bracket (a
parenthesis, an array or object literal and each value or computed key
in one, arguments, an index, a template substitution, a block, a
function body), each prefix operator and pending `new`, the right of
an assignment, a conditional's branches, each `**` waiting for its
right operand, an arrow's concise body, and each statement inside
another (an `if`'s branch, a loop or `with` body, a label's statement, a
`switch` clause). A parse lexes each token once under the goal the
grammar wants where it stands, and again at most when a `}` turns out
to close a template substitution, when a `/` was looked at before the
grammar knew whether an operand stands there, when a "use strict"
directive changes what the next token may be, or when `let` or
`async` at the start of a statement or a `for` head is an identifier
and it and the next token are read again.
Each step does constant work beyond the tokens it takes and the
list it finishes, so a parse is
linear in its source, and the work it did (tokens lexed, steps taken,
name-table slots visited) is the caller's to read.

Automatic semicolon insertion follows §12.10: a semicolon is inserted
before a token no production takes when a line terminator precedes it,
before `}`, at the end of the input, and after a do-while's `)`; never
where it would make an empty statement or a `for` head's semicolon. A
line terminator ends `yield`, `return`, `break` and `continue` before
their operand, is a SyntaxError after `throw` and before an arrow's `=>`,
keeps `++` and `--` from being postfix, and keeps `async` from
beginning an async function.

Early errors are values with spans, the first one ending the parse:
reserved words and keywords spelled with escapes as identifiers;
strict code's reserved words, `eval` and `arguments` bound or assigned,
`delete` of a name, `with`, legacy octal literals and escapes (a
"use strict" directive refusing one in an earlier directive, and a
function's name and parameters judged again when its own body is
strict); duplicate parameters in strict code, arrows, methods and
non-simple parameter lists, and strict directives with non-simple
parameters;
redeclarations against §14.2.1, §14.12.1, §14.15.1, §15.2.1 and §16.1.1,
`let` as a lexical name and `const` without an initializer; assignment,
update, `for`-`in` and `for`-`of` targets; arrow parameters through
CoverParenthesizedExpressionAndArrowParameterList; `**` after a unary
operator and `??` beside `||` or `&&`; an untagged template's escape
without a value, a template or a `new` on an optional chain; a
duplicate `__proto__` or an initialized shorthand in an object literal
(checked between statements and on leaving a function, after resolving
patterns in that context); accessor
parameter counts; two `default` clauses; duplicate and unreachable
labels and `continue` to a label of no loop; `break`, `continue`,
`return` and `new.target` outside what admits them; a function or
lexical declaration where only a statement may stand. Each check is
constant time: an atom carries its innermost open lexical declaration,
its innermost open `let`, `const` or block function (which a `var`
conflicts with through a catch parameter shadowing it), its last `var`
in an open function and its innermost open label, a scope, function
or label leaving restores what it overwrote, and a clock stamping
scopes and `var`s tells whether a `var` came inside a scope.

Class bodies, heritage and computed keys are strict. After parsing,
private names resolve against the innermost enclosing declaration,
including later declarations in the same body. A missing declaration
is an early error. The private scope begins at the body.
A getter and setter may share a private name only when both are static
or both are instance members. An arrow inherits its enclosing method's
permission to use `super` and a field or static block's restriction on
`arguments`.

A generator admits `yield` and `yield*` at assignment precedence
(§15.5). A generator parameter or an arrow head containing a yield
expression is an early error. A nested function has its own grammar
for yield. Only ordinary function declarations participate in Annex
B's extra binding for sloppy blocks.

Async functions, methods and arrows admit `await` at unary precedence
(§15.8, §15.9). A call of the unescaped name `async` with no line
break before the opening parenthesis can become an async arrow head
when followed by `=>`. The parser checks for forbidden `await` in the
parameters, including in defaults and computed keys. Their bodies
admit `for await` with an `of` head (§14.7.5), including `async` as
an assignment target. Async generators (§15.6) admit both `yield` and
`await` in the body and neither in parameters. Nested functions have
their own grammar.

The Module goal (§16.2) uses strict syntax throughout, including
the module lexer goal, top-level await and `import.meta`. Static
imports and exports leave the executable statements in the strict
body and record the requested modules, local bindings, indirect
exports, namespace exports and stars on the AST. Atom equality checks
duplicate exports, including quoted names. Checking local exports
at the end permits forward declarations. The parser does no loading
or linking.

`Engine::run_module` takes a closed graph from a synchronous
`ModuleLoader`. The embedding supplies already admitted bytes, a URL
for `import.meta` where available and stable identities. It owns
resolution, fetching and policy. A graph lives for one entry run unless
the host allows dynamic import or the loader opts into sharing.
Both use the same realm cache and require stable identities across
entries. Sharing alone grants no permission to request imports.
An idle host can release cache roots with `retain_modules` when its
loader will never refer to those identities again.
Traversal compiles each identity once with an explicit stack. Once a
unit has copied out its linkage and code, the engine releases parser
storage if either the syntax nodes or the UTF-16 buffer alone had more
than 256 KiB of capacity. Script installation, including eval and
function constructors, releases large parse buffers on the same
terms. Small parses reuse their storage. Named
and star exports converge to direct bindings, with explicit exports
taking precedence. Missing and ambiguous imports fail before any
body runs. `Engine::begun` says whether the last script or module got
to run at all, and tells an import the loader does not have from text
that does not compile or link. The heap budget bounds the number
of modules. A graph also admits at most four million units of linkage
work including lookups and ordering export names.

Each body gets a private environment. Declaration prologues run
first across the graph so cycles see hoisted functions and the
temporal dead zone. Import cells refer to the exporting record and
name. Namespace objects expose these cells as live properties in
UTF-16 order, reject assignment and allow only compatible
definitions. Bodies run in depth-first postorder as a resumable
task.

`import(specifier, options)` evaluates its arguments in order before
converting the specifier to a string and collecting the enumerable
own string keys and values of `options.with` when supplied.
Conversion errors and denied requests reject
the promise. A host must explicitly enable dynamic imports and
service the bounded queue. After a task it reads `pending_import`,
resolves the specifier relative to its referring module or script,
and calls `run_import` with an admitted identity and
loader or a refusal. Each reply starts another resumable task. The
engine never performs I/O. Hosts admit only JavaScript. Nonempty
attributes and requests for deferred evaluation (`import.defer`)
reject with TypeError. With imports enabled, `import.source`
rejects with SyntaxError before host resolution or fetching.
No supported module format provides a module source object.
`run_script_at` lets a host associate a classic script with a stable
referrer. Nested code inherits the referrer of its defining source.
`run_script` leaves it absent for the default script base.

An opting-in host supplies stable module identities for the realm.
At most 1024 imports may be pending at once. Pending imports and
retained linked modules share the heap budget. Repeated imports share namespace
identity, live binding cells and evaluation outcomes. Internal jobs
adopt an asynchronous graph's completion before resolving a dynamic
import to its namespace.
A cached throw takes effect at its place in the evaluation order,
after linking. Cancellation drops requests made in that task and
leaves earlier requests queued. Completed dependencies keep their
identities. A cancelled evaluation cannot restart or supply a
namespace to another importer, which receives a TypeError.

A module with top-level await, or one waiting on an asynchronous
dependency, has a result promise. The traversal records strongly
connected components. Within a cycle a body waits only on earlier
dependencies in postorder. Outside it an importer waits on the cycle
root. An importer parked after its declaration prologue uses the
same saved register window as an async function. Promise jobs count
down its dependencies, running its body once on success or passing
on the first rejection without entering the body. Siblings run
while another body is waiting. A settled entry yields undefined
or throws the rejection at the job checkpoint. An entry waiting on
a future task instead returns its promise.

Annex B admits a labelled function and wraps a plain function in
an implicit block when it is an `if` branch in sloppy code. Duplicate
plain functions in a sloppy block share one binding initialized from
the last declaration. Only an unlabelled declaration copies it to a
function-level variable. A simple catch parameter permits a `var` of
the same name, preserving conflicts with enclosing lexical names.
In sloppy code a single `var` identifier in a `for`-`in` head may run
an initializer before the right operand.

Static import attributes are refused as "not supported yet" with their
span (`Feature`). A strict `with` is always an early syntax error.
Direct eval inherits its caller's
strictness, private scope and permissions for `new.target`, `super`
and `arguments`.

## Values and the heap

A heap reference is an index into one of the heap's typed arenas, a
`u32`, with a 16-bit generation. Freeing a slot advances its
generation, and a slot whose generation would wrap is retired, never
reused (its few bytes of slot stay, once per 65,536 lives of that
slot), so a reference kept past its object's life never names the
object that reuses the slot: it fails its check. A failed check is an
engine fault ("Bounded work"), which ends the page's script, never a
read of another object. The arenas are typed, so a reference names
its kind and is checked against it: objects, strings, symbols, shapes
and environments. BigInt values refer to canonical atoms in the string
arena under their own tag.
The object arena holds ordinary objects, functions (a closure holding
its environment and its code; a built-in, its number), arrays, array
and string iterators, maps and sets and their iterators, ArrayBuffers,
DataViews, typed arrays, proxies and revokers, promises and their
resolving functions, and the
engine's hidden objects no script value ever names: a function's
compiled code, immutable once made and shared by its closures; an
accessor property's getter and setter; a `for`-`in` enumeration's
state, async-from-sync adapters, async generator request queues,
pending reactions, queued jobs and promise combinator records.
Keeping code in the object arena lets a handle scope root it while it
is installed. Each arena indexes blocks of 512 slots through a
directory under the heap's budget. A short last block can grow without
moving earlier slots. The index and generation address the same slot
across growth, whether live, free (on a free list, reused last-freed
first) or retired.

A `Value` is an opaque `u64`, NaN-boxed: a double is its own bits, read
with `f64::from_bits`, every NaN, quiet or signalling, of either sign
and any payload, canonicalized to `0x7FF8_0000_0000_0000` so no payload
crosses; anything else lies in the payload of a negative quiet NaN,
which no stored double is, as a 3-bit tag over 48 bits: an arena index
and generation (strings, BigInts, symbols, objects), or an immediate
(`undefined`, `null`, a boolean, an `i32`, and the engine's own hole:
the marker of a lexical binding in its TDZ and of an array's missing
element, which the interpreter never lets a script hold). A number
that is integral,
in `i32` range and not -0 is always the integer immediate, so each
value has one encoding: equal bits are always SameValue, and SameValue
is equal bits for every kind but strings, which compare by contents
unless both are atoms. Shapes and
environments are never values: the heap references them by typed
indices of their own. No `unsafe`, no pointer and no transmute is
involved: a `Value` is an integer td-js decodes.

Each heap has an identity, drawn from a process-wide counter, and a
handle the engine gives its host (a `Rooted` value a binding holds, a
function a timer will call) or a built-in (a handle scope and its
locals, below) carries it, so a handle from one page's heap presented
to another's is refused, never resolved there. A `Value` and the typed
references have no bits left for it: they are checked for liveness and
generation, not identity, so the engine and its bindings keep each
heap's values with that heap and hand the host only handles for what
it holds. One heap is one realm: one global object and its intrinsics,
for one page. td-web has no frames, so a page never holds a second
realm.

What keeps a value alive across allocation, besides being reachable
from another live one:

- **The root table**, the host's: `root` gives a `Rooted` handle,
  whose slot has a generation as an arena slot does, so a handle used
  after `unroot` is stale, not another root.
- **Handle scopes**, for Rust code (a built-in) holding values across
  an allocation, as "Collection" requires. Scopes nest, and a `Local`
  carries its scope's serial, so a local of a closed scope is stale
  even after a later scope reuses its place. A value is rooted only in
  the innermost open scope; rooting into an outer one is refused, never
  done by closing the inner one under its user. Closing a scope closes
  every scope still open inside it, so one a built-in left open on an
  error path is released with its caller's.
- **The register stack**, the interpreter's frames' registers, a root
  traced whole up to its length. Past the top frame's registers the
  interpreter also roots, for the length of one instruction, the values
  a conversion made and still holds (a primitive `valueOf` gave, a
  string being joined).
- **The frame stack** keeps each frame's code, environment and active
  continuation live. Suspended registers, code and environments are
  traced through the generator object or a promise reaction.
- **The exception in flight**, from its throw to the handler's `Catch`.
- **Pins**: each heap operation pins the references it was given for
  its length, so its own collections keep them. A caller roots only
  what it holds across two operations.

An object's properties are laid out by a shape, a hidden class: each
shape adds one key, with its attributes, to its parent's, so an
object's slot for a key is its place in the chain, and objects given
the same keys in the same order share one shape through the parent's
transitions. A shape lives while an object or a child shape holds
it. Each shape links at most `MAX_TRANSITIONS` (64) weak children.
On the first overflow the heap tries once to reserve 4,096 weak
handles. Refusal leaves overflow children unshared. The high bits
of mixed parent and property indices and attributes select one
slot. A hit requires a live child at its recorded generation with
that exact parent, key and attributes. A collision can only lose
sharing. The root serves as an empty slot since it has no parent.

An object past
`MAX_SHAPE_PROPERTIES` (128, initial) properties, or one that deletes a
property or changes one's attributes, keeps its own dictionary
instead: its keys in order, indexed by a table hashed by SipHash-1-3
keyed per heap ("Determinism"), deleted entries squeezed out in place
once they are at least eight and as many as the live ones. An object holds
`INLINE_SLOTS` (4) property values inline and the rest in an overflow
vector. A shaped object holds the vector header beside its shape.
On conversion move the vector into the separately budgeted dictionary
after building its index. A refusal leaves all slots with the shape.
The key list and shadow set of a for-in enumeration likewise
share one separately charged header. Their storage and traced edges
stay with the owning object until sweep. Property keys are atoms or symbols, compared by identity.
An accessor property's slot holds its hidden getter-and-setter object,
its attributes marked as an accessor's. An array keeps its elements
dense, a hole for each one missing, and its `length`, at least as many:
a write at most `DENSE_GAP` (1,024) past the dense ones extends them
with holes, so an array made at its length (`new Array(n)`, `map`,
`Array.from`) fills up dense. One further, or below a length already past
them in an array that has any ordinary property, which could be an
element the dense ones would hide, is an ordinary property keyed by the
index's atom, so `a[4294967294] = x` costs one property, not four billion
slots.

A per-engine cache holds 64 named-property entries in 32 two-way sets.
The high bits of mixed shape and atom indices select a set, shared
across bytecode sites and reads and writes. A new entry replaces the
older of the two. Only an ordinary object with a shaped own data
property qualifies. Each entry guards both shape and name by full
identity including generation. Guards are weak and never dereferenced.
Reads fetch the current slot. Writes require its writable bit and
use the same object mutation barrier as uncached writes. Attribute
changes or deletion switch to a dictionary and bypass the cache.
Accessors, inherited names and exotic receivers take the ordinary
interpreter path.

Maps and sets share an insertion-ordered table. Each slot holds an
entry and the head of an independent hash bucket. Keys use the same
keyed hash as property names over canonical value bits. String keys
are atoms, negative zero becomes positive zero and all NaNs share a
representation. This gives SameValueZero without coercing objects.
Deletion unlinks the entry and releases its edges immediately. A full
table compacts before the next insertion, doubling only if more than
half the slots are live. In a Map or Set each insertion has a unique,
increasing serial number, preserved through compaction and never reused
on clear. An iterator or `forEach` resumes at the next serial, by direct
offset where contiguous and binary search otherwise. WeakMap and
WeakSet share this table with the serial word available for marking.

An ArrayBuffer owns a budgeted byte vector. A detached buffer has
no vector. The optional maximum of a resizable buffer reserves no
storage. Growth reserves before writing and zeroes the new range,
restoring the original length if interrupted. Shrinking keeps capacity
for reuse. Transfer moves an exactly sized allocation or builds a
fresh one before detaching the source. A view holds a traced
reference to the buffer, a byte
offset and either a fixed byte length or a length tracked to the end
of the buffer. It computes bounds afresh after any coercion.

Each realm has a child budget under its site process's td-alloc root
("Memory"). It covers the arenas, strings, overflow vectors, tables
and mark stack. `Engine::new` uses that budget for all storage.
`Engine::with_compiler_budget` also accepts an enclosing budget
for parser storage, the compiler and validator, retained source
for function text, and shared code including constant and child
tables. Function objects and runtime values stay on the heap.
The collector still traces all code references and the last
owner releases the code.

## Collection

The collector is non-moving and precise. It marks from the
roots (the realm, the interpreter's frames and registers, the job and
timer queues, the host's rooted handles, and the DOM nodes script can
reach, "The mutable tree") with an explicit mark stack, never by Rust
recursion, then sweeps each arena, freeing unmarked slots and advancing
their generations. A mark stack that cannot grow falls back to
rescanning the arenas for marked objects with unmarked children, slower
and bounded by the heap's size. `WeakMap` and `WeakSet` mark as
ephemerons; `WeakRef` and `FinalizationRegistry` are cleared, and their
callbacks queued as host jobs, after a collection.

As built, the roots are the root table (the realm's intrinsics among
its entries), the open handle scopes, the register stack, the frame
stack, the exception in flight, the current operation's pins and the
root shape. The realm roots its promise job queue. The web binding's
rooted dispatcher retains timers and DOM wrappers. A private set
keeps targets of successful WeakRef construction and dereference
through the task, including suspensions and its final microtask
checkpoint. Cancellation also drops the set. A registry marks its
callback and held values, but keeps weak targets and unregister
tokens. Once the ephemeron fixed point is reached, dead weak slots
are cleared. Registries with cleared cells form an intrusive queue
rebuilt before each sweep. The queue adds no roots. Unregister can
still remove pending cells, and an unreachable registry can die.
The host may run one cleared cell as a later resumable task through
`Engine::run_cleanup`. No callback runs during collection.

A string or a symbol is
marked where it is reached, a rope's pieces over a stack as deep as a
rope may be, a symbol's description with it; objects, shapes and
environments go through the stack. Every object,
shape or environment slot is made with room reserved for it on the
mark stack, so marking never needs the stack to grow, even in the
collection a refusal forces. Each live slot needs room for at most
one outstanding entry. Returning a partially traced referent to the
stack reuses its room after it was popped. A slot a collection frees
can be reused with no more room. The rescan stays as the fallback
for a stack held short. The collector prunes linked transitions
between marking and sweeping. The overflow table treats stale
handles as misses without tracing or unlinking them. The collector
rebuilds the weak atom table after the sweep. A reference found stale while marking, or a failed verification
after a collection, is an engine fault, after which the heap refuses
every operation that allocates and is only good to drop.

Automatic marking starts at a safepoint after the budget grows by
`MIN_HEADROOM` (256 KiB) on a fresh heap. After each collection it
starts when either of two measures has grown by its headroom.

- The budget's use must grow by at least the previous use or
  `MIN_HEADROOM`, whichever is larger.
- For occupied arena bytes, take the larger of the previous count
  and a quarter of the previous budget use. Halve that growth allowance
  at half the budget and halve it again at three quarters, leaving
  room for other allocations as the arenas fill. Always allow at
  least `MIN_HEADROOM` of growth.
  The five traced arenas count each live slot at its storage size.
  Reusing a free slot changes this count without a new budget charge.
  The quarter floor spaces out sweeps after a large burst and when
  payloads outside slots account for most of the heap.

Both measures use the state after the last sweep. The thresholds
only schedule marking. Every arena allocation remains fully charged.

A reachable WeakMap marks values only for marked keys. Its other
entries wait on their object or symbol key in a list linked through
the unused serial words. The first mark of a key moves its list to
a work list drained alongside the mark stack. Even a reverse chain
of symbol keys needs no recursion, additional allocation or repeated
table scans. A rescan skips weak tables already visited. WeakSet
entries never mark their keys. Before sweeping, both kinds of weak
collection unlink entries with unmarked keys. They release an empty
table's storage when possible and compact in place when at least half
of the used slots have become holes. A nonempty table keeps its
capacity for reuse, so pruning needs no new backing store.

The heap's verifier checks, after a collection, that every reference a
live referent or a root holds names a live referent of its kind at its
generation, that each arena's live, free and retired counts match a
recount and its free list holds every free slot once, that no mark is
left set, that every atom is in the table once and found by its probe,
that every handle-scope local carries the serial of its scope, and that
shapes, linked transitions (at most `MAX_TRANSITIONS` counted)
and dictionaries
keep their counts and indices (every index cell empty or naming an
entry, each live entry named once and found by its probe, a cell left
empty). It checks each collection's live count, hash links and lookup
of each live key, iterable tables' insertion order, the brand of each
iterator's source and that no pending ephemeron links remain.
It allocates nothing and never recurses.
A heap made with `verify` runs it after every collection, a failure
being an engine fault; with `stress`, every safepoint collects. The
self-differential tests ("Testing") run with both.

An idle host sharing a budget with the heap can use
`Engine::collect_idle` before retrying a refused allocation.
A collection runs only at a safepoint: between instructions, where
every live value is in a register or a frame, or inside a built-in at
an allocation, where every value the built-in holds is in a rooted slot
of a handle scope the collector traces; a built-in keeps no `Value` in
a Rust local across an allocation or a call back into script. Each of
the heap's own operations that may allocate is a safepoint of that kind
on every path, one that finds nothing to make too, so stress mode
collects wherever a caller's rooting hole could show:
it reserves what it needs before it writes, collecting there when the
budget refuses and reserving again once, so a refusal leaves every
property, value and root as it was (an object may have changed its
representation, to a dictionary or compacted) and nothing the
operation made is collected before it is reachable. Built-in
functions are written so that nothing they do is visible until they
commit: one refused memory before its first visible step (a callback
into script, a write to an object) undoes nothing because it changed
nothing, and the interpreter collects and runs it again whole. One
refused after such a step is never run again: it collects and retries
that allocation alone, in place. A refusal after a full collection is
out of memory: the page's script ends, uncatchably, as an engine fault
does, and the page's DOM stays as it was last laid, the status row
saying why. A limit the language itself names (an array's length past
2³² − 1, a string past `MAX_STRING`, a `BigInt` past `MAX_BIGINT_BITS`
(2²⁰, initial), an `ArrayBuffer` past `MAX_BUFFER` (64 MiB, initial))
is the language's `RangeError`, which script may catch.

Each automatic mark step pops at most 64 referents and scans at
most 1,024 slots across their variable-length strong payloads. Each
array element, environment binding, held value, saved register,
constant, child code reference or other vector entry costs one slot.
Strong table keys and values count separately. An object property
includes its dictionary key if present. Fixed fields are traced
on each visit. Only the top of the stack may be partial. A single
offset records the total slots scanned so far in that referent.
No pointer into movable storage survives a pause.

A backward write barrier keeps a marked object or environment gray
on mutable access, including moving a registry cell during cleanup.
A slot bit coalesces repeated writes until the final pause. A changed
parent's partial offset is discarded before resuming. Shape transitions
are weak. The strong links of a shape, string or symbol cannot acquire
new targets after creation.

These limits give no time bound. Root scans and marking the pieces
of a rope remain synchronous. The final pause scans the roots again
and traces changed parents in full.
Weak tables first link their ephemerons there, so entries can move
freely between pauses. The collector finishes the resulting work,
including any overflow rescans, and sweeps before returning. An
object that became unreachable during marking can survive that
cycle. Explicit collection, allocation retry and stress mode start
a fresh full mark, dropping any partial marks and offset so the retry
can use all reclaimable space.

The DOM and the heap are traced together: a node script holds keeps its
tree reachable as the tree requires, and an event listener, an expando
property or a callback a node holds is traced from that node, so a cycle
through the DOM and script is collected by the one tracer when nothing
else reaches it ("The mutable tree"). The current web binding traces
detached trees at selected task boundaries using a private WeakMap
of wrapper groups (td-js-web/DESIGN.md, "Detached trees").

## Strings

A string is held as Latin-1, a byte a code unit, while every unit fits,
else as UTF-16; concatenation builds a rope, flattened when read
indexwise, its depth bounded so a flattening needs no recursion. Property
keys and identifiers are interned atoms, compared by identity. A string
is at most `MAX_STRING` code units (`2²⁶`, initial); past it the
operation that would make it throws `RangeError`, and a longer string
asked of the heap itself is an engine fault.

A string is always held in the narrowest form its units fit, so equal
strings share a representation. Atoms are found through an
open-addressed table, at most half full, hashed by SipHash-1-3 over the
string's UTF-16LE units under the heap's key ("Determinism"): a string
with no atom yet becomes its contents' atom, never copied. The table is
weak: an atom nothing else holds is freed by the sweep, and the table
rebuilt in place at its size.

A concatenation shorter than `ROPE_MIN` (32 units) is copied flat; a
longer one is a rope of its two pieces, at most `MAX_ROPE_DEPTH` (64)
deep: one that would go deeper flattens its deeper piece first. A rope
is normally flattened in place over an explicit stack of that depth
before reading units (an index, a comparison, a number's parse, an
atom). Iterator inclusion tests and built-ins appending strings to
UTF-16 buffers instead read flat runs directly, walking down at most
`MAX_ROPE_DEPTH` levels per run and charging per code unit. A rope's
flat form is Latin-1 exactly when both pieces were. A
string built a piece at a time in a loop therefore costs a copy every
64 pieces; a growable flat form is a later part of "Performance and
hardening".

At the DOM boundary text is UTF-8, as td-html holds it: a string script
writes into the tree is encoded, and a lone surrogate in it becomes
U+FFFD (a documented departure: browsers' DOMs hold UTF-16 and keep
it). Read back, the tree's text is decoded to a string, so such a
string does not round-trip through the DOM.

An atom's units are copied before committing any table growth. On a
refusal the retry can then reuse the old table if the sweep made room.

## Numbers, BigInt and Date

A number's shortest round-trip digits come from `core`'s
`Display` for `f64`, and a numeric literal or `Number(string)` is parsed
by `core`'s correctly rounded `str::parse`; td-js lays the digits out
as ECMAScript's `Number::toString` does (exponent form below 10⁻⁶ and
from 10²¹), and writes radix conversion, `toFixed`, `toPrecision` and
`toExponential` itself, from the exact decimal value of the double, so
their ties fall where the specification puts them.

BigInt magnitudes have little-endian 16-bit limbs with no leading
zero. A final code unit 256 or 257 records the sign and forces
contiguous 16-bit storage. Zero has only a positive sign marker.
Weak interning gives equal BigInts equal value bits. Marking retains
their atoms, and no ordinary string compares equal across tags.

Arithmetic uses budgeted scratch, two's complement streams for signed
operations, schoolbook multiplication, long division and repeated
squaring. Size is limited to 2²⁰ magnitude bits. Each inner loop
charges fuel and polls the host. Mixed comparison uses the exact
binary64 significand and exponent. Conversion back to Number rounds
ties to even. Radix conversion packs bits for powers of two and
otherwise uses chunks fitting a 32-bit word.

`Date` stores an invalid value or an integral Unix millisecond within
100 million days of the epoch. td-calendar converts between signed
days and Gregorian dates. The host supplies Unix milliseconds for
`Date.now`, `Date()` and `new Date()`, coarsened to 1 ms ("Timing").
The monotonic clock used for deadlines is separate.

The session's zone comes from the system's source-built tzdata
(applications/app-environment.md). td-web can load it through
td-civil-std's `local_zone`. The host exposes the offset east of UTC
in seconds at an instant, and a borrowed list of every possible offset
for a variable zone, at most 256 TZif types plus two footer offsets.
These rules stay with the host. The default zone is UTC. A local
time repeated on a backward jump uses its earliest matching instant.
For a skipped time the engine locates the jump by binary search and
uses the preceding offset. Local conversion precedes TimeClip.

`Date.parse` and construction from a string share a bounded parser
for the Date Time String Format and the engine's English local and
UTC forms. Without an offset, dates alone are UTC and dates with
a time are local. Input outside 96 ASCII units is invalid. The three
`toLocale*` methods use fixed en-US formats. Formatting uses inline
scratch space and allocates the result on the script heap.

## Compiler

The compiler takes the parser's tree and gives one unit of register
bytecode per function, the script first. Bytecode is bytes: an opcode,
then its operands, each a little-endian `u32` whose kind the opcode's
table names (a register, a constant, a name, a jump target, an inner
function, an environment scope, a depth and slot, an immediate). Beside
the bytes a unit carries its constants, its inner functions, the
environment scopes it pushes (each with its parent scope and size), the
sizes of the environments its closures capture, and its exception
handlers (a range of instructions, a target and the scope to restore).

It never recurses: scope analysis and emission each run over an
explicit stack of work items, so a long chain of operators or a deep
nest of statements costs heap, never Rust stack. Analysis is two walks:
the first declares every binding where ECMA-262 puts it (`var`s and
top-level functions in their function, §10.2.11; lexical names in their
block, `for` head, `switch` or `catch`; a named function expression's
own name in a scope of its own, §15.2.5; the implicit `arguments`
binding), the second resolves each reference through a table from name
to its innermost binding, saved and restored as scopes open and close,
and marks a binding captured when a function other than its own refers
to it. A captured binding lives in an environment, as does each
parameter shared with a mapped arguments object. The rest live in
registers. `this` and `new.target` are bindings of their non-arrow
function, captured when an arrow refers to them. A script's top-level
`var`s and functions are the global object's properties and its `let`s
and `const`s the realm's declarative record, both reached by name at
run time, with GlobalDeclarationInstantiation's checks (§16.1.7) first
and its bindings made in its order (functions by their last
declaration, then `var`s as declared);
the names `var`s bound are the global record's [[VarNames]], a hidden
object's keys, so a later script's `let` of one is refused even where
the property stayed configurable.

Patterns use explicit work stacks in both parser and compiler. The
parser checks assignment targets and records the bound names of each
binding pattern. The compiler emits an iterator record and a close
handler per array pattern. Object rest copies enumerable properties, tracking excluded
own keys, including symbols, only when there are preceding properties.

Parameter expressions run in a separate scope before the body scope
opens. Parameters initialize left to right from the incoming registers,
with later bindings still in their temporal dead zone. A body `var`
sharing a parameter's name starts with its value (§10.2.11). A rest
parameter gets a fresh array of the remaining actual arguments. The
function's `length` stops before the first default or rest parameter.
Sloppy block functions also set a function-level `var` where B.3.2.1
admits one; a script's such `var`, unless a real `var` shares its name,
is declared and set only when no other script's lexical binding has
its name (B.3.2.2), which only the run can tell.

Registers are allocated as a stack: a frame's first three are the
callee, `this` and `new.target`, then the parameters, the function
scope's bindings, and per block its bindings and temporaries. A call
puts the callee, `this`, a slot for `new.target` and the arguments in
consecutive registers at the top, where the callee's frame begins.

A lexical binding is the hole until initialized; a read or write of
one checks it (§9.1.1.1). A `for` loop's `let` bindings, when captured,
are copied to a new environment each iteration (§14.7.4.4); a
lexical `for`-`in` or `for`-`of` binding is in its TDZ while the right
side is evaluated. Each iteration copies the environment with its
bindings uninitialized, so a closure the head made keeps the TDZ one.
A `for`-`of` loop keeps the iterator, its `next` and a completion flag
in registers. Its handler covers the assignment and the body. A jump
or return that exits the loop closes the iterator through the same
dispatch as a `finally`; a throw takes the path that preserves its
exception. A `for await` loop awaits each `next` result before
checking `done` or reading `value`. On an early exit it looks up
`return` once and awaits its result if present. A separate handler
keeps the original exception when closing throws or rejects. The
same dispatch resumes returns and outer jumps after a successful
close.

A script's completion value (§14,
UpdateEmpty) is kept in one register: `if`, loops, `with`, `switch` and `try`
set it to `undefined` as they begin and as a `catch` begins, expression
statements write it, and a `finally` block writes one of its own,
copied out only when the block ends by `break` or `continue`. A
`finally` block is entered with a completion kind and value in two
registers (normal, throw, return, or one of the jumps leaving through
it) and dispatches on them when it ends; a `break`, `continue` or
`return` leaving through several is routed through each in turn.

A BigInt literal loads its digit string and converts it with
`BigLiteral` at evaluation, including in literal property names.
Each regular expression literal owns a hidden constant sharing a
compiled program and UTF-16 source. Only `NewRegExp` may name that
constant. It creates a fresh instance with its own `lastIndex`.
Each tagged template site has one constant holding its frozen
cooked array with a frozen `raw` array. Closures share a budgeted
copy of the source, with each function's span for `toString`. One
function's bytecode is at most `MAX_BYTECODE` (16 MiB), its registers
`MAX_REGISTERS` (65,536), its constants `MAX_CONSTANTS` (2²⁰), an
environment `MAX_ENV_SLOTS` (65,536) bindings, and each table 2²⁰
entries; past one the script is refused with a SyntaxError.

Annex B.3.2.2 adds the extra block function globals at §16.1.7 step
12, before the ordinary global functions and variables are created.

## Interpreter

An engine holds one heap and its realm, the intrinsics in one hidden
array the root table holds: the global object, the realm's declarative
record, `Object.prototype`, `Function.prototype`, `Array.prototype`,
the error prototypes, and the atoms the interpreter names. A script is
parsed, compiled and validated, each unit's code then installed as a
heap object, inner functions first, under a handle scope until the
script's frame roots it. Parsing, compiling, validating and building a
unit's code leave the heap unchanged until they finish, so a refusal
of the budget there collects and runs the step again once before it
is out of memory. A `for`-`in` enumeration can run script as it goes.
Only the failed reservation retries, so no trap runs twice. Its set
of visited keys and the duplicate check for proxy keys use the
heap's keyed value hash.

A frame holds its code, its current environment and how many it pushed,
the first of its registers, the next instruction and where its caller
takes its result. Calls and returns push and pop frames; nothing in a
JavaScript call is a Rust call. A callee's registers begin at its
call's in the caller's, so a return gives the register stack back to
the caller's length, its dead temporaries past the call `undefined`;
entering a script function lets go of every register past its own, the
arguments beyond its parameters (which its `arguments` object holds
where it has one) and those dead temporaries alike, so arguments that
apply or a bound function spread are not held while it runs. A
throw unwinds to the innermost handler covering the instruction,
popping environments to the handler's scope, frames as it leaves them.

A generator call initializes its parameters, bindings and hoisted
functions, then suspends before the first statement. Suspension saves
the frame's register window, environment chain, strict class state and
next instruction on the heap. A resume enters that frame on the
interpreter stack with a fresh caller and return register. Copying
registers costs one fuel each. Completion, an escaping exception or
host cancellation releases the active generator's frame.

`yield` resumes with a completion kind and value in registers. A
throw goes through the surrounding handlers, a return through the
compiler's existing return paths, including iterator close in
destructuring and `for`-`of`, and any pending `finally`. A `yield*`
loop caches the delegate's `next`, looks up `throw` or `return` as
needed and, for a synchronous generator, forwards each unfinished
result object unchanged. Calls to delegate methods share the native
callback limit.

An async function or arrow reserves a result promise in the register
after its parameters before evaluating defaults. It runs synchronously
until it returns, throws or suspends at an `await`. A return resolves
that promise, adopting thenables. An exception escaping the frame
rejects it, including during parameter initialization. Both paths
return the promise to the caller.

`await` applies PromiseResolve with the intrinsic Promise constructor.
A synchronous exception here goes through the current handlers.
Otherwise the engine saves the frame as for a generator and attaches
a reaction to the awaited promise. The reaction restores the frame
as a job even for a fulfilled promise. A rejection resumes with a
throw at the await site, so ordinary handlers, iterator closing and
pending `finally` completions apply.

An async generator initializes its parameters synchronously like a
generator. Each `next`, `return` or `throw` has its own result promise.
A traced FIFO holds the active request across awaits and queues later
ones, including calls from inside the generator. A plain yield awaits
its value. An async `yield*` awaits each delegate method's result,
then reads its `done` and `value` and yields or finishes accordingly.
After a yield, a queued request can resume the frame in the same job.
Resuming with a return awaits its input, so rejection throws at the
yield site. A return expression also awaits before leaving enclosing
handlers. Completion drains remaining requests in order, pausing to
await each return value. The head leaves the queue before resolution,
since the result's `then` getter can issue more requests. Cancelling a
task completes an active generator or one whose queued resumption is
discarded. Its abandoned requests stay unsettled. Later requests see
the completed generator. Cleanup also discards dependent reactions on
the engine's abandoned request and function results, adapter promises,
unstarted thenable jobs and intrinsic `then` results. This includes
adoption through the intrinsic `then`, where the resolver pair stays
private. Cleanup splices these lists into the discarded job queue
without allocation or recursion. It leaves externally controlled
promises alone, including custom capabilities and resolvers a thenable
could have retained. It does not infer abandonment across promise
combinators. Other inputs may still settle a group. Where a required
input never settles, the group and its waiters can remain pending.

The operators follow ECMA-262 §7.1, §7.2 and §13 over the heap's
values: ToPrimitive through OrdinaryToPrimitive, ToNumber with
StringToNumber's grammar, ToString with Number::toString, abstract and
strict equality, IsLessThan with its left-first order, string
concatenation into ropes, and IEEE 754 arithmetic, `**` through
td-math's `pow` with the language's own cases. Properties follow §10.1
for ordinary objects (data and accessor properties, a failed write a
TypeError in strict code) and §10.4.2 for arrays. Functions get
`length`, `name` (inferred where §8.4.5 names an anonymous one) and, as
constructors, `prototype`; `new` makes the object from the callee's
`prototype`. A sloppy function's `this` is the global object for
`undefined` and `null`, a primitive's wrapper for a primitive. A sloppy
function with simple parameters maps each supplied argument for a
name's last occurrence to the corresponding parameter (§10.4.4.7).
`MapArgument` links the indexed property to the same environment
slot that closures and direct eval see. The ordinary property keeps
the attributes. A successful deletion, conversion to an accessor or
loss of writability severs the link. A non-writable data property
keeps the value at that point. After the last link goes, the map
releases its environment. Strict functions and non-simple parameter
lists use unmapped arguments (§10.4.4.6).

A class evaluates its keys once, installs methods, initializes its
inner immutable name and runs its static initializers in source order.
Instance initialization runs before the base constructor's body or
after binding the result of `super()` in a derived constructor. A
default derived constructor forwards the original arguments directly.
Field initializers and static blocks run in ordinary bytecode frames.
Private methods and accessors precede the fields. Each class evaluation
binds fresh private keys, stored as symbols inaccessible to script.
Each branded object holds a separate hidden property table. Reflection
and prototype lookup see only the object's public properties.

A method's closure records its home object. A method environment
retains the closure, `this` and `new.target` so arrows and direct eval
share the same receiver and can resolve the current super base. The
derived receiver starts as a hole and may be initialized only once.
The collector traces those references, initializer lists, private
tables and member keys along with the rest of the object graph.
For computed references, including `super[key]`, td-js follows
the deferred key conversion in the pinned test262 suite. This differs
from ECMAScript 2024. The read or write converts the key once after
the base is known. Deleting a super reference throws before conversion.

The errors the interpreter throws are objects of the error prototypes,
with [[ErrorData]], and their `message`. A callback a built-in runs (an
accessor, a `valueOf`, a comparator) never ends a slice (it runs below a
built-in), so a host bounds it by the cancel flag ("Bounded work"),
which td-web's window thread sets atomically.

## Built-ins

The realm's intrinsics are made with the engine, each built-in function
an object of `Function.prototype` carrying its own `length` and then
`name` (§10.3.4; a getter's `get description`, a symbol-keyed method's
`[Symbol.hasInstance]`), the prototypes' methods writable and
configurable but not enumerable (§18). A built-in gets `this` unboxed
(built-ins are strict), its arguments in registers and `new.target`;
it roots what it holds across an allocation or a call into script on
the register stack past the frames (the handle scope of "Collection"
for a built-in), and every heap operation retries a refused allocation
in place after a collection, so a built-in never needs running again
whole. A built-in visiting elements, keys or code units one by one
(moving them, reading them through [[Get]], defining them) charges one
fuel for each and reads the deadline and the cancel flag at least every
`CHECK_EVERY` of them ("Bounded work"), as does each step unwrapping a
bound function or `call`, each key an object's own keys are gathered
from and each element a length cut deletes, charged before anything
changes so a deadline met there leaves no half-done change. `shift`,
`unshift`, `splice` and `copyWithin` move a dense array's elements in its
storage, one fuel for every `MOVED_AT_ONCE` (16) and one more, where
script could not tell: no element moved or replaced is a hole, `length`
is writable, and past the end the array is extensible and no prototype
has a property there or is anything but an ordinary object or an array
of no elements (one fuel for each index and prototype looked at). Any
other object's elements move one by one through [[Get]] and [[Set]]. A
prototype walk is not charged: it is bounded by the objects there are,
as the interpreter's own property lookups are. None recurses in Rust on
anything script controls: a built-in calling back into script re-enters
the interpreter below `MAX_NATIVE_DEPTH`; `Function.prototype.call` and
`apply` and a bound function are unwrapped where the interpreter enters
a callee, in place in the registers, so a call through them adds no
Rust frame (an unwrapping that never reaches a function, `apply`
applying itself to an array holding itself, is "too much recursion"
past `MAX_FRAMES` steps); one call passes at most `MAX_ARGUMENTS`
(65,536) arguments.

As built:

- The URI globals (§19.2.6) encode Unicode scalars as UTF-8 and check
  percent sequences strictly. A malformed sequence or a lone surrogate
  during encoding throws URIError. Annex B's `escape` and `unescape`
  work on UTF-16 units, including unpaired surrogates.
- **Object** (§20.1): the constructor; `assign`, `create`,
  `defineProperty`, `defineProperties`, `entries`, `freeze`,
  `fromEntries`, `groupBy`,
  `getOwnPropertyDescriptor(s)`, `getOwnPropertyNames`,
  `getOwnPropertySymbols`, `getPrototypeOf`, `hasOwn`, `is`,
  `isExtensible`, `isFrozen`, `isSealed`, `keys`, `preventExtensions`,
  `seal`, `setPrototypeOf`, `values`; `Object.prototype`'s
  `hasOwnProperty`, `isPrototypeOf`, `propertyIsEnumerable`,
  `toLocaleString`, `toString` (with `@@toStringTag`), `valueOf`, and
  Annex B's `__proto__` accessor and `__defineGetter__`,
  `__defineSetter__`, `__lookupGetter__`, `__lookupSetter__`.
  [[DefineOwnProperty]] is ValidateAndApplyPropertyDescriptor
  (§10.1.6.3) with arrays' (§10.4.2.1, ArraySetLength §10.4.2.4, which
  stops above a non-configurable element) and string wrappers' fixed
  indices and `length` (§10.4.3); objects have [[Extensible]], and an
  array's `length` can be made non-writable. An array element given
  attributes of its own moves the array's dense elements to ordinary
  properties first. `Object.prototype` has an immutable prototype
  (§10.4.7). [[OwnPropertyKeys]] gives indices ascending, then strings
  (an array's and a string wrapper's `length` first), then symbols, as
  added; the keys are gathered into a new array before any script can
  run, so a getter deleting a property cannot free a key still to come.
- **Reflect** (§28.1). Its thirteen operations require an object target.
  `get` and `set` forward an explicit receiver, including `undefined`.
  Property and prototype updates return the success flag and propagate
  exceptions. `ownKeys` preserves the order above and converts indices
  to strings. `apply` and `construct` check the target and any explicit
  new target before reading the argument list. Like Function's `apply`
  they gather array-like elements in rooted registers and reuse the
  call window. A distinct `new.target` survives bound functions and
  determines the constructed object's prototype.
- **Proxy** (§10.5, §28.2). Each of the thirteen internal methods
  captures the target and handler before trap lookup and forwards a
  missing trap. Calls and construction retain the original receiver
  or new target. Revocation releases both references and the revoker's
  reference to the proxy, keeping callability and constructibility
  fixed. Successful traps are checked against the target after the
  call, including nested proxies and non-extensible targets. Trap keys
  are strings or symbols. `ownKeys` preserves trap order and rejects
  duplicates before filtering by key kind. A `for`-`in` enumerator
  snapshots one object's keys at a time, checks descriptors as it
  visits them and retains the keys that shadow inherited properties
  across prototype changes. A cyclic or indefinitely expanding
  prototype walk throws `RangeError` past its initial object count.
- **Function** (§20.2): `Function.prototype` itself (a function giving
  `undefined`), restricted `caller` and `arguments` accessors, `apply`,
  `bind` (bound functions, §10.4.1, their `length` and `bound` name),
  `call`, `toString`, `@@hasInstance`.
- **AsyncFunction** (§27.7). Async functions, methods and arrows
  inherit from its prototype and have no construct operation. The
  constructor observes the host's string compilation policy and
  parses parameters separately as `Function` does.
- **GeneratorFunction** (§27.3) and generators (§27.5). The constructor
  uses the same string compilation policy and parameter checks as
  `Function`. A generator function is callable only, with its own
  prototype inheriting the shared generator methods `next`, `return`
  and `throw`. These check the receiver and refuse re-entry while
  executing.
- **AsyncGeneratorFunction** (§27.4) and async generators (§27.6).
  The constructor follows the same compilation policy. These functions
  are callable only. Their instances inherit from the async iterator
  prototype through the shared async generator prototype. Its methods
  reject the request promise on an incompatible receiver.
- **Boolean** (§20.3), **Symbol** (§20.4: the constructor, `for`,
  `keyFor` over the GlobalSymbolRegistry, `toString`, `valueOf`,
  `description`, `@@toPrimitive`, `@@toStringTag`, and the thirteen
  well-known symbols), **Error** and the six NativeErrors (§20.5:
  `message`, `cause` through InstallErrorCause, `toString`; a NativeError
  constructor's prototype is `Error`); the **Number** and **String**
  constructors and their wrappers' own `toString` and
  `valueOf`: `Number.prototype.toString` in any radix, its integer part
  by repeated division and its fraction to the double's precision,
  rounded half to even, as the major engines lay it out (the
  specification leaves the form to the implementation).
- **BigInt** (§21.2). Callable conversion, primitive wrappers,
  `asUintN`, `asIntN`, `valueOf`, radix `toString` and en-US
  `toLocaleString`. JSON serialization consults `toJSON` even on a
  primitive BigInt and rejects any BigInt remaining after replacement.
- **Array** (§23.1): the constructor, `isArray`, `of`, `from`, `fromAsync`, the
  species accessor, unscopables and all
  prototype methods. Generic operations take lengths up to 2⁵³ − 1.
  Sorting collects into rooted registers before a stable bottom-up
  merge. Flattening uses an explicit stack bounded by `MAX_FRAMES`.
  A recursive join of an active receiver contributes an empty string.
  `fromAsync` awaits one step or array-like item at a time, using
  the async-from-sync adapter for synchronous iterators. A traced
  builder retains the output, mapper, receiver and input across jobs.
  A mapper or write failure awaits iterator closure before rejecting
  with the original reason. Abandoning a job abandons its output.
- **Synchronous iteration** (§7.4, §22.1.5, §23.1.5, §27.1): array
  `keys`, `values` and `entries`, with `values` the iterator method on
  arrays and arguments objects. String iterators yield one code point
  per step. Each iterator holds its source until completion, refuses
  re-entry while executing a step and completes on an exception.
  `Array.from`, `Object.fromEntries` and `Object.groupBy` cache `next`,
  closing the iterator if processing an item throws. The original
  exception takes precedence over any thrown by `return`.
- **Iterator** (ECMAScript 2025 §27.1) is an abstract base class. Its
  prototype's `constructor` and `@@toStringTag` accessors let a derived
  object shadow the property. `Iterator.from` accepts strings, iterables
  and direct iterators. It wraps iterators outside this prototype chain,
  forwarding `next` through the cached method and looking up `return`
  each time. The lazy helpers `map`, `filter`, `flatMap`, `take` and
  `drop` keep a traced source record and callback or count. They reject
  re-entry while stepping and release all records on completion.
  `flatMap` also traces the current inner record and closes it before
  the outer on early return. The consumers `every`, `some`, `find`,
  `forEach`, `reduce` and `toArray` advance directly, closing on early
  success or failure of a callback. A failed source step propagates
  without closing. Argument errors close even before reading `next`.
  Following the pinned suite, `take` and `drop` reject finite limits
  above 2⁵³ − 1 while accepting positive infinity.
  The iterator extensions include eager consumers `includes` and `join`.
  `Iterator.concat` captures iterable methods eagerly but opens and
  closes only the current iterator. `chunks` and `windows` allocate
  incrementally. Overlapping windows keep a private traced buffer and
  yield fresh arrays. Only the initial undersized window can be
  returned with `"allow-partial"`.
  `Iterator.zip` and `Iterator.zipKeyed` acquire all sources eagerly.
  Each step produces a fresh array or null-prototype record. Shortest,
  longest with padding, and strict length modes share the same traced
  list of open sources. Closing visits live iterators in reverse order
  and preserves the first exception.
- **Asynchronous iteration** (§7.4, §27.1.3–4) first tries
  `@@asyncIterator`. If absent or null, an adapter holds the synchronous
  iterator and its cached `next`. Its `next`, `throw` and `return` methods
  preserve argument presence. They turn synchronous errors into
  rejections and unwrap each result's value with intrinsic promise
  operations. A reaction creates a fresh result object. Two details
  follow the pinned suite's rules beyond ECMAScript 2024. A failure
  resolving an unfinished `next` or `throw` value closes the source
  while preserving the rejection. A missing `throw` closes the source
  and rejects with TypeError if closing succeeds.
- **Typed arrays** (§10.4.5, §23.2). The ten Number element kinds
  (including Float16Array), BigInt64Array and BigUint64Array share the abstract
  TypedArray constructor and prototype. Their views use little-endian
  elements. Length-tracking views ignore an incomplete trailing element.
  Canonical numeric strings stop lookup even for an invalid index.
  Other names are ordinary properties. Indexed assignment converts
  before checking bounds. Immutable buffers reject indexed writes
  without conversion, including inherited and invalid indices. As
  in the pinned suite, methods validate writable species results
  at creation, even with zero elements. This precedes mapping.
  Uint8Array also supports hex and base64 encoding, decoding and
  prefix writes. The static factories validate and count before
  allocating the result. In-place decoding commits only complete
  chunks and reports both consumed code units and written bytes.
  Options run before measuring a possibly resized view.
  Construction and `from` consume an iterator before conversion or
  read and convert one array-like element at a time. The prototype
  methods use the internal length. Iterators check it on each step.
  `set` preserves the original elements across overlapping views.
  `slice` copies forwards even when the species result overlaps.
  Sorting is stable, with negative zero before positive zero and NaNs
  last by default. BigInt elements compare exactly. Constructors,
  `set` and species creation check the Number or BigInt content type
  even for empty views. BigInt reads create primitive values whose
  storage is independent of the backing bytes.
- **ArrayBuffer and DataView** (§25). Fixed and resizable buffers
  support `isView`, slicing with species construction, resizing and
  transfer. DataView reads and writes Number and BigInt elements in
  either byte order at unaligned offsets. The pinned suite's extensions
  include immutable buffers, the detached getter, half precision
  (also `Math.f16round`) and zero byte offset and length for an
  out-of-bounds view. Element access on such a view throws TypeError.
  BigInt writes retain the low 64 bits in two's complement.
- **Map and Set** (§24.1–2). Their constructors cache the receiver's
  adder before obtaining the iterator and close on entry or adder
  errors. Both provide size, insertion, membership, deletion, clearing,
  live iteration and `forEach`. Map also has `get` and `groupBy`. The
  pinned suite's `getOrInsert` and `getOrInsertComputed` are supported
  beyond ES2024. The computed form checks callability even on a hit
  and looks up the slot again after the callback.
- **WeakMap and WeakSet** (§24.3–4). The constructors follow the same
  iterable protocol as Map and Set. Weak keys may be objects or symbols
  outside the global symbol registry, including well-known symbols.
  Both support insertion, membership and deletion. WeakMap also has
  `get` and the pinned suite's two upsert methods. Invalid keys miss
  on lookup or deletion and throw on insertion.
- **Set operations** (ES2025 §24.2.4). `union`, `intersection`,
  `difference`, `symmetricDifference`, `isSubsetOf`, `isSupersetOf` and
  `isDisjointFrom` require a Set receiver. They read the other object's
  `size`, `has` and `keys` in order, even when size decides the result.
  Composition creates an ordinary Set directly. `difference` takes a
  copy before any membership or iterator call. `union` and
  `symmetricDifference` copy after obtaining the iterator and before
  advancing it. Membership tests on the receiver and walks over its
  entries stay live across callbacks. A relationship test that ends
  iteration early closes the iterator.
- **Number** (§21.1) also has its constants, predicates, formatting
  methods and `parseInt` and `parseFloat`, the same functions as the
  globals. The global `isNaN` and `isFinite` coerce their arguments.
  Specified precision rounds once from the exact finite decimal
  expansion, using at most 768 significant digits in fixed storage.
  Default en-US grouping rounds the shortest form to three places.
- **Math** (§21.3): constants and functions, including `random` from
  the top 53 bits of a fresh host word, separate from the hash key.
- **String** (§22.1): `fromCharCode`, `fromCodePoint`, `raw`, indexed
  access and UTF-16 well-formedness, concatenation, padding, repetition,
  trimming, slicing (including Annex B's `substr`), literal searches,
  split and replacement with substitutions, callbacks and symbol hooks.
  Literal matching uses a budgeted prefix table. Case mapping and
  normalization use td-unicode. Pattern methods dispatch through
  well-known symbols and the realm's RegExp intrinsics.
  `localeCompare` compares code points, and `trimLeft` and `trimRight`
  alias `trimStart` and `trimEnd`. Annex B HTML methods wrap the
  receiver in markup, replacing double quotes in attribute values
  with `&quot;` and preserving every other code unit.
- **Error.isError** checks the internal error brand without invoking
  traps or following prototypes. **SuppressedError** creates that
  brand and defines non-enumerable `error` and `suppressed` fields
  after any message, without processing cause options.
- **Promise** (§27.2) and **AggregateError** (§20.5.7). The constructor
  calls its executor synchronously. Each pair of resolving functions
  shares a slot consumed before reading a thenable's `then`. The
  thenable call is a job with a fresh pair. A pending promise holds its
  reactions in registration order. Settlement stores the result and
  appends the whole list to the realm's FIFO queue. Later reactions go
  directly to the queue. Chaining through `then`, `catch` and `finally`
  supports species constructors. The statics are `resolve`, `reject`,
  `withResolvers`, `try`, `all`, `allSettled`, `any`, `race`,
  `allKeyed` and `allSettledKeyed`. Combinators
  read the constructor's `resolve` once and close the iterator on a
  failure processing an item. Until delivery, holes in a private array
  mark which per-item callbacks can still contribute a result. Keyed
  groups retain each enumerable own key before its slot and create
  the null-prototype result in input key order.
- **JSON** (§25.5): `parse` builds realm objects directly, including
  own `__proto__` data properties and UTF-16 code units. `stringify`
  supports property lists, space, replacers and `toJSON`. Parsing and
  the traversal for revivers and serialization use explicit stacks
  bounded by `MAX_FRAMES`. A cycle during serialization is a TypeError.
- Primitive wrapper objects and ToObject (§7.1.18): a primitive's
  properties are looked up on its wrapper's prototype, with the
  primitive as the receiver (a setter there runs with it as `this`); a
  sloppy function's `this` is the primitive's wrapper (§10.2.1.2).
  ToPrimitive consults `@@toPrimitive`, InstanceofOperator
  `@@hasInstance`, the intrinsic `Function.prototype[@@hasInstance]`
  followed inline so a chain of bound functions is a loop.
- An arguments object is of its own class (`[object Arguments]`), its
  `callee` the function in sloppy code with simple parameters and
  %ThrowTypeError% otherwise.

Dynamic compilation (§19.2.1, §20.2.1) asks the host's
`allow_compile_strings` before compiling. A refusal throws EvalError.
A direct call requires both the identifier and the intrinsic function.
A script containing a possible direct call or a `with` statement
keeps local bindings in environments with private maps from names
to slots. Analysis and emission use the same test for a call of
the identifier `eval`, including one in parentheses. Merely taking
its value, accessing a property, optional calls and tagged templates
do not require these maps. Eval declarations use a fresh
lexical record. In sloppy code variables reach the nearest function
record or the global object. Closures retain those records. Indirect
eval and constructed functions start at the global environment.
Assignments in dynamic code save the target's environment depth before
evaluating the right-hand side. A nested eval can change the names in
that chain while the active caller retains the same environments.

A sloppy `with` statement pushes an object environment. Name lookup
checks inherited properties and Symbol.unscopables. An assignment
or update resolves the environment once. Reads and writes still
check whether the property exists, even through a proxy. A method
resolved there uses the object as receiver. Closures and direct
eval retain access to the object through the environment chain.
Array and argument spread drain the source iterator into a fresh array,
one step per loop. A call with spread keeps that array in the call's
new.target slot until the arguments reach their final registers. The
ordinary argument bound applies. Object spread copies own enumerable
properties using a key snapshot and rechecks each descriptor before Get.
The Function constructor parses the parameters separately and checks
the combined source is a single function covering the entire wrapper.
All of these calls share the engine's budget, fuel and recursion bound.

An error's `stack` comes with the rest of the language.

Each pass over arguments charges per argument, including copying the
arguments of a bound function, gathering and moving an array-like for
`apply`, building the arguments object and visiting `Object.assign`'s
sources.

## Bounded work

Every instruction is charged fuel by its class: a plain operation one,
a call or a property miss more, an allocation by its size, and a
built-in by the elements, code units or limbs it visits, so a
`sort` of a long array or a long string's `replace` costs what it does.
As built: `FUEL_PLAIN` (1), a property or global access, `in` or
`instanceof` `FUEL_PROPERTY` (2), an instruction that allocates an
object, closure or environment `FUEL_ALLOC` (4), a call, `new` or iterator operation
`FUEL_CALL` (16), and a backward jump `FUEL_BACK_EDGE` (4) more;
a built-in charges one for each element, key, byte or code unit it visits,
or for sixteen elements it moves within a dense array ("Built-ins").
The interpreter checks fuel before charging each instruction or
advancing its program counter. Exhaustion ends the slice at the next
resumable check ("Suspension"), even in straight-line code. With
positive fuel one instruction can run even if it costs more than the
remaining fuel. A backward exception handler counts as a back edge
too. The task resumes at the handler with the exception in flight.

The interpreter checks the host's deadline and cancel flag on slice
entry and at least every `CHECK_EVERY` instructions. A classic script
checks before parsing. Parsing, compiling, installation and module
linking still run synchronously. Link-time declaration prologues
charge fuel and poll the host. A module body may suspend only once
linking has finished. A built-in charges fuel and checks the deadline and
cancel flag at least every `CHECK_EVERY` elements, code units or limbs
(4,096, initial). This covers `join` over an array-like of length
2³² − 1. A cancellation or expired deadline ends the task as soon
as it is seen, including inside a built-in. A forced layout's cascade and
layout work ("Rendering updates") is converted into fuel and charged
to the task that forced it, counting toward its slices and
`SLOW_TASK` as its own instructions do.

- **Frames.** A call pushes a frame on the interpreter's own frame
  stack, heap storage charged to the script budget, never a Rust frame:
  a JavaScript function calling another adds no Rust recursion.
  `MAX_FRAMES` (10,000, initial) bounds the depth; past it the call
  throws `RangeError`, as browsers' "too much recursion" does.
  Generators and async functions keep their frames in the heap, so they
  suspend without a Rust stack. A built-in that calls back into script
  (a comparator, an accessor, a Proxy trap, a callback of `forEach`)
  re-enters the interpreter, at most `MAX_NATIVE_DEPTH` (64, initial)
  deep. Proxy property and internal slot operations can nest through
  forwarding and target checks alone. Each reserves four units of that
  same depth budget and throws `RangeError` on exhaustion. Untrapped
  calls and construction forward in the dispatch loop.
- **Parsing.** The parser keeps an explicit stack, never recursing in
  Rust, and refuses nesting past `MAX_NESTING` (1,024, initial) with a
  `SyntaxError`. One source is at most `MAX_SOURCE` (4 MiB of UTF-8 or
  its code units, initial), a script's body, an `eval`'s or a
  `Function`'s text alike; one function's bytecode, registers and
  constants are bounded by `MAX_BYTECODE`, `MAX_REGISTERS` and
  `MAX_CONSTANTS` ("Compiler"). The compiler, too, never recurses.
- **Validation.** Bytecode is checked before it runs, by a validator
  separate from the compiler: every opcode known and whole, no
  instruction falling off the end, every register within its frame (a
  call's whole run of registers included), every jump and handler to an
  instruction boundary in its function, every constant, name, inner
  function and scope in its tables, every inner function after its
  parent (installation goes last first), generator operations confined
  to generator code, await and async iteration confined to async
  code, synchronous delegation yields confined to synchronous
  generators, async delegation results confined to async generators, and
  the `arguments` register past the fixed registers, incoming parameters
  and any result promise. A parameter map
  index must be in range in sloppy code with simple parameters and
  an `arguments` register. It gives each reachable
  instruction one static scope state, the same however it is reached:
  a push must name a scope whose parent is the state, a pop must have
  one to pop, each environment depth and slot must name a binding the
  chain at that state holds, each closure must be made where the chain
  matches the one its code was compiled against, and each handler must
  restore a scope around every potentially throwing instruction it
  covers. A jump out of the region can pop that scope before its final
  nonthrowing moves and branch. Retained script source is checked once
  for generalized UTF-8 and each span for bounds and code point
  boundaries. Its work is the
  code's length times the nesting of environments. A script any of
  whose functions fails it never runs: its run ends with an engine
  fault. The interpreter still reads through checked accesses, turning
  any failure into an engine fault, which validation makes unreachable.
- **Engine faults.** An invariant the engine relies on found broken (a
  stale handle, a validated bound exceeded, a counter overflowing) ends
  the page's script, uncatchably, with "engine fault" in the status row,
  the page's DOM staying as last laid. td-js never panics.
- **Determinism.** Given the same host inputs (the clocks, the random
  bits, the order jobs and fetch answers arrive in, and what the page's
  budget admits, which other pages under the same root share), a run
  makes the same choices: fuel, collections and property orders depend
  on nothing else. A property map's hash is keyed per heap from the
  host's random bits, so a page cannot flood one.

**Suspension.** A task runs in slices of `SLICE_FUEL` (1,400,000,
measured: a loop of property writes, calls and arithmetic took 9.5 ms
a slice in a release build on the development host). A slice ends at a
fuel check with no built-in's frame below it in the interpreter, so
the task can be resumed exactly there; one that runs out inside a
built-in, or a built-in's callback, ends at the next such check, while
the deadline and the cancel flag are honoured at once wherever they
are seen. Promise jobs after a script returns or throws are part of
its task, under its fuel, slices, deadline and `SLOW_TASK`, so a job
that queues itself forever is a slow task like any. Promise handlers
run as built-in callbacks. A slice may end between jobs or inside a
resumed async function or async generator, with the script completion
still rooted. The next job waits for this one to finish or suspend.
Regular expression compilation and execution in a built-in charge
each step and poll cancellation and deadlines as other native calls
do. They complete within a native call and yield at the next bytecode
boundary. Each compilation or search has a limit of 2²⁵ steps,
including retries. Reaching it throws RangeError. Suspending within
a match remains future work. Between slices the content thread answers the window
("Threads"): a stop, a freeze, a relayout of the last laid page. A task
still running past `SLOW_TASK` (10 s, as Firefox's slow-script
warning) has the status row say the page's script is slow and name the
key that stops it ("Stages", "Bindings and integration"); stopping ends
the task and every later one of that page, as out of memory does.

**The deadline and the cancel flag** are the host's, and each ends
the task alone; the engine runs the next ("The host"). The deadline is
an instant on the host's monotonic clock, for a host that holds a task
to a fixed time, such as a test runner; td-js-web sets none for a
page's task, whose script the person ends, not a clock. The cancel
flag is an atomic the host may set from any thread: td-web's window
thread sets it, without waiting on the content thread, when the person
stops a slow script, navigates or closes the tab or quits, or a site's
process is to end, and it ends the task wherever it is next seen. A
callback a built-in runs (a comparator, a `replace` function, a
`forEach` callback, an accessor, a Proxy trap) runs below that
built-in's frame, so no slice ends until it returns: one that loops
holds the content thread, and every page on it, until it returns or
the flag is set. The window thread is not held: it paints the last
layout and takes td-web's own keys ("Events and input"), and it times
`SLOW_TASK` itself from the task's start, which the content thread
publishes as an atomic, so a task held below a built-in is named slow
as any is.

The browser starts the warning clock before requesting execution
in the child. Its renderer waits for a reply and services binding
calls while the window can still paint and request cancellation.
The child's control thread can interrupt its VM thread even inside
a native callback. The host owns the communication deadline and
termination through the process descriptor. A blocked task delays
the shared render lane until it ends or the user stops it.

## The host

td-js asks nothing of the system; its host trait supplies:

- the monotonic clock and the wall clock (coarsened by the host,
  "Timing");
- random bits for `Math.random`'s generator and the property-hash keys
  (td-js-web takes secure bytes for the Web Crypto methods separately
  from its page host, including in isolated realms)
- the host's tasks and timers, whose order is the host's;
- module loading: the source of a module specifier resolved against its
  referrer, or a refusal, asynchronously;
- a print sink, for the test runner's `print` and the console;
- offsets from the session's zone for `Date`'s local time
  ("Numbers, BigInt and Date");
- the deadline and the cancel flag a task is checked against
  ("Bounded work").

td-js-web is that host for a page, and td-web, in turn, is td-js-web's
("Web bindings"); td-js's own test runner is another ("Testing").

As built, the trait has the print sink, random bits, wall time and zone
offsets, the monotonic clock, its deadline and the cancel flag. An engine
takes its hash key when it is made, from the host's random bits.
A task runs a script with some fuel. It ends normally (its completion
value the engine's result), by an exception that escaped (the result
the value thrown, a script
that never parsed or compiled throwing its SyntaxError), suspended
(`resume` continues it with more fuel, and no other script runs
meanwhile), or terminated: out of memory, an engine fault, past the
deadline or cancelled. After out of memory or a fault the engine
refuses every later task; after a deadline or a cancel it runs the
next, dropping jobs still queued for the terminated task. The engine
drains promise jobs before reporting the script's completion. An
exception escaping a job leaves that completion unchanged. There is
no host notification of unhandled rejections yet. The loader
accepts a graph gathered by the host before execution. The optional
dynamic import queue admits later graphs at task boundaries.

A host may retain a completed task's plain function or arrow as a
`Callback` and invoke it as a new task. It is rooted on its own heap
until release. Callbacks enter the same interpreter, fuel, suspension,
termination and promise job machinery as scripts. The host passes
numbers, strings and byte sequences directly, without building source.
`Argument::Bytes` copies a borrowed slice into a fresh fixed
ArrayBuffer before the callback starts. The engine charges the
copy and checks cancellation in chunks. Going past the ArrayBuffer
capacity bound is a host contract fault. Only trusted
setup code receives the optional native function that calls
`Host::binding`. No global name publishes it. The binding reads
numbers, UTF-16 text and fixed buffer sources without calling script,
reports bounded work against the slice and returns data or an error.
Long host operations check cancellation themselves. The host used
to resume a realm must implement the same bindings for that realm.

`Binding::buffer_source` lends only the visible bytes of an ArrayBuffer,
typed array or DataView, empty when detached. It refuses resizable
backings. No borrow spans an allocation safepoint. The host may
reserve output bytes with `Binding::byte_storage`, which can collect,
and return a fresh fixed ArrayBuffer with `Reply::ArrayBuffer`.
The vector moves into the heap. A reply backing charged to another
budget or past the engine's ArrayBuffer capacity bound is a host
contract fault. For UTF-8 replies, `Binding::text_storage` reserves
scratch space with the same collection retry.

`keyed_hash` is the hash of property names, under a key the host gives,
for the host's own tables of names a page chose.

An idle host can release the last task's result or uncaught exception
with `Engine::clear_result` before running another task.
A binding on the local engine can tell whether promise jobs are
draining with `Binding::in_jobs`. Use it before relaying a call.
It conveys no authority and the wire format omits it.
For copying data graphs, `Binding::data_kind` reads a non-proxy
argument's internal class. Its fixed names distinguish ordinary
objects, arrays, dates, strong maps and sets, mutable fixed attached
buffers and views. Other classes give no name. A view's underlying
buffer must be checked separately. The host never obtains a handle.

For a private wrapper cache, `Binding::collect_weak_keys` takes
indices of a private WeakMap and an empty private Set in the call.
It runs a full collection and copies the surviving keys to the Set
while both arguments are rooted. No raw script handles cross the
boundary. The caller owns these collections exclusively and must
never expose this operation or accept a page-supplied collection.

## Regular expressions

td-ecma-regex compiles and matches ECMAScript patterns with the `d`,
`g`, `i`, `m`, `s`, `u`, `v` and `y` flags, named groups, lookbehind,
the `v` flag's set notation and string alternatives, and legacy
syntax outside `u` and `v`. The shared compiler uses td-unicode for property
escapes and emoji strings (td-ecma-regex/DESIGN.md).
Case-insensitive matching canonicalizes as
the specification says, by simple case folding under `u` and `v` and by
upper-casing otherwise. A pattern is compiled into a program bounded by
`MAX_PATTERN` (65,536 UTF-16 units) and its capture count; matching
backtracks over an explicit stack, every step charged to the caller's
fuel, so a pathological pattern costs its caller time it measures,
never a stack overflow or an unbounded wait.

RegExp construction, exec, test, compile, source and flag accessors,
toString, escape, and the five symbol hooks are installed per realm.
Exec materializes capture arrays with UTF-16 offsets, unmatched entries
set to undefined, named groups on null-prototype objects and optional
indices. String search, match, matchAll, split and replacement honor
custom exec methods. MatchAll iterators trace the cloned matcher and
input until exhaustion. Replacement snapshots match results before
invoking callbacks and shares GetSubstitution with literal replacement.
Legacy RegExp static match accessors remain unimplemented.

td-page checks a control's `pattern` with the `v` flag, anchored as
HTML anchors it, under a fixed step budget: a pattern that does not
compile is ignored, as HTML has it, and one past its budget lets the
form go as an unchecked constraint does (td-web/DESIGN.md §10, "Form
controls").

## Unicode tables

td-unicode supplies Unicode 17.0.0 ID_Start, ID_Continue, White_Space,
space separators, default case mappings and simple case folding, and
canonical and compatibility decomposition and composition. For
td-ecma-regex it also supplies General_Category, Script,
Script_Extensions, the binary properties ECMAScript names and the
emoji properties of strings. The inputs, pins and generator are
td-mime/UNICODE.md's ("Shared tables"). They are reviewed pins within
the existing class (TRUST.md, "Pinned upstream data"). td-js uses no
ambient Rust or host Unicode tables.

The case and normalization methods walk the rooted, flat receiver by
scalar and preserve lone UTF-16 surrogates as boundaries. Default case
conversion applies the unconditional SpecialCasing mappings. Lowercase
also tests Final_Sigma, tracking the preceding non-ignorable scalar
and scanning through any following case-ignorable run. Each probe ends
by the next sigma, so total lookahead is linear. The locale methods
use the same default mapping.

`normalize` uses td-nfc's ordering and composition engine with the
canonical or compatibility decomposition. For NFD and NFKD, the source
answers no composition. The source checkpoint holds the string handle,
extent, offset and pending decomposition of at most 18 scalars in at
most 128 bytes. The cursor including its four checkpoints takes at most
768 bytes plus the separate 3,072-byte scratch on the target stack.
These are live only after any form coercion has returned. One scratch
serves all runs. The source, lookahead, replay, transitions and output
are charged to the active interpreter and its host checks. The result
uses the usual budgeted UTF-16 buffer and string length bound.

## Web bindings

The classic and module queue, DOM bindings, event dispatch
and snapshot API are built. td-js-web/DESIGN.md defines their current
scope. td-web/DESIGN.md, "Page scripts", narrows external sources
to same-origin HTTPS and integrity-pinned anonymous HTTPS classics
unless the person opts a site into cross-origin classics, modules
and imports. The site permission also enables external scripts
added by scripts. Text alone on a script-created element stays
inert. The engine cannot synchronously reenter the page from a
DOM binding. The rest of this section describes the target platform.

td-js-web gives a page's script the platform it expects, over the
crates td-web already makes pages with. What it binds at the
bindings stage, and what is breadth after it, "Stages" lists; this
section is the model every binding follows.

The binding installs DOMException in pages and dedicated workers
(td-js-web/DESIGN.md, "The binding"). Both the in-process engine
and the site process construct named DOM exceptions in the calling
realm. The site's native error channel still drops diagnostic text.

### The mutable tree

td-html's document becomes mutable for script (td-html/DESIGN.md,
"Mutable document"): nodes inserted, removed and replaced, attributes
and text set, through operations that check HTML's hierarchy rules and
throw `HierarchyRequestError` where the DOM does. A `NodeId` carries a
generation, as a heap reference does, so an id kept past its node's
freeing names nothing. A node removed stays alive while script or
another part of the tree holds it; one no root reaches is freed by the
collector's sweep, which traces the tree as part of the heap
("Collection"). Each node script has touched has one wrapper object,
found through a per-heap map from id to wrapper, so `a === b` holds for
the same node however it was reached.

Mutations append records, for `MutationObserver` and for the rendering
update to learn what changed, charged to the script budget and drained
at the end of each task; a task whose records would pass
`MAX_RECORDS` (65,536, initial) has the rendering update take the tree
as wholly changed and `MutationObserver` callbacks told of the records
kept, the rest dropped. `innerHTML`, `outerHTML` and
`insertAdjacentHTML` parse through td-html's fragment parser, with the
same bounds as a document's parse. Individual attribute edits keep
the parse's name and value byte limits. The live script budget pays
for the attributes retained, including those past a start tag's count
limit. A tree edit that would take a node
past td-html's `MAX_DEPTH` (256) is refused with `HierarchyRequestError`
(a documented departure: browsers nest deeper), as a parse past it is
refused. Selector matching for `querySelector`, `querySelectorAll`,
`matches` and `closest` uses td-css's matcher over the live tree
through td-dom's query adapter (td-dom/DESIGN.md, "Projection and
API"). Matching is bounded by td-css's matching steps, charged to
the task's fuel.

Live child, class and name collections keep the node slots paid for
by the last walk. An edit that can affect membership invalidates
the saved result. See td-js-web/DESIGN.md, "Task lookups".

### Script execution

A page with script is parsed whole first, with td-html's scripting flag
on, so `noscript` holds raw text and shows nothing. Its scripts then
run in document order, as if every classic script were `defer`: the
`<script src>` bodies are fetched as subresources ("Fetch") once the
document is parsed, gathered with its other subresources
(td-web/DESIGN.md §10, "Waiting"), as td-html parses with no network
access, and each runs once those before it have; an `async` script
runs when it comes. Then `DOMContentLoaded`,
and `load` once the page's sheets, pictures and fonts have settled
(td-web/DESIGN.md §10, "Waiting", "Subresources", "Web fonts"). A
module script (`type=module`) is fetched with its imports, in CORS
mode, and runs in the same order. Parsing never pauses for a script,
so there is no `document.write`: it and `writeln` do nothing, and the
page's script notes count them (a documented departure; a page that
writes its own markup shows without it). Inline event handler attributes
(`onclick="…"`) are stored as inert text, including when set by script.
Handlers installed as functions follow the event dispatch rules.

A `<script src>` body is run only when its type allows it: one served
as `image/*`, `audio/*`, `video/*` or `text/csv` never runs, a module
or a script served with `x-content-type-options: nosniff` runs only
under a JavaScript MIME type, as Fetch and HTML have it. Its text is
decoded by its byte order mark, its `content-type`'s `charset`, the
element's `charset` attribute, else the page's encoding, through
td-charset, as HTML orders it. An error thrown by a script of another
origin fetched without CORS reaches `onerror` and `error` events as
HTML's muted "Script error.", its message, place and value withheld.

A script element runs at most once, as HTML's "already started" flag
has it. One the fragment parser made (`innerHTML`, `outerHTML`,
`insertAdjacentHTML`, td-html/DESIGN.md, "Mutable document") is marked
already started as it is inserted and never runs, wherever it is moved
later. One a script made (`createElement('script')`) runs when it is
first connected to the document with a `src` or text, a `src` one
fetched then and run as an `async` one is, an inline one at once,
each under the page's policy ("Content Security Policy"); moving or
inserting it again runs nothing.

A `javascript:` URL activated by the person on a page runs as that
page's script, under its policy's inline rule; one typed or pasted into
the address row runs nothing.

What a script changed is the page shown, not the page fetched: `Ctrl+S`
and `Ctrl+U` keep saving and showing the body and markup that arrived
(td-web/DESIGN.md §5, "Saving"; §8, "Source"), and a reader view is
written from the snapshot shown (td-web/DESIGN.md §8, "Reader view").

### Rendering updates

The window paints immutable things (td-web/DESIGN.md §10, "Pipeline and
threads"); script mutates. Between them stands a snapshot: at a
rendering update, the content thread copies the live tree into an
immutable `Document` holding the same node ids, cascades and lays it
out as a page is today, and hands the layout to the window, which
installs it on its next turn and lets the one it replaces go back
(td-web/DESIGN.md §10, "Handover"). td-dom and td-layout keep reading
an immutable document (td-dom/DESIGN.md, "Projection and API";
td-layout/DESIGN.md §1). An update runs after a task that mutated the
tree, at most once each `FRAME_MS` (16 ms, initial), the page's
`requestAnimationFrame` callbacks first; updates coalesce, so a burst
of mutations is one copy and one layout.

Each update copies the whole tree and cascades and lays out
the whole page again, except that a text-only change can reuse the cascade
(td-layout/DESIGN.md §2, "Text updates"); structural sharing between snapshots and
incremental restyle and relayout are their own stage ("Stages",
"Incremental restyle and relayout"), each measured before and after.
A script that asks for geometry or computed style (`offsetWidth`,
`getBoundingClientRect`, `getComputedStyle`) has the content thread
take that snapshot and lay it out at once, synchronously, as browsers
force a layout; the result serves the next update too while nothing
mutates meanwhile. `getComputedStyle` reports no `:visited` style, which
td-css never matches. A panic caught while the content thread makes a
page's snapshot or layout (td-web/DESIGN.md §3, "Memory") ends that
page's script too, since its live tree may be left inconsistent; the
page stays as last laid.

### Events and input

The window keeps hit-testing, as it does: a click, a key or the wheel
is resolved there against the layout shown, to a node id. With each
update the page publishes which event types it listens for; input of a
type nothing listens for acts at once on the window, as it does without
script, so a page that listens for nothing keeps today's latency. Input
of a listened type is sent to the content thread with its node id, which
dispatches it through capture, target and bubble; its default action
(following a link, focusing, checking a box, submitting a form) is
taken after the dispatch, unless a listener cancelled it. A node freed
since the layout was made gives the event to its nearest ancestor still
alive, else the document. Wheel and touch listeners are passive:
scrolling is the window's and never waits on script. A dispatch the
person caused grants the page transient user activation for
`ACTIVATION_MS` (5 s, as Firefox's).

td-web's own window keys, those of td-web/DESIGN.md §8's table with
`Ctrl` or `Alt` held, its function keys, and the script toggle and the
key that stops a slow script, are taken on the window thread and never
dispatched to the page, so no page can cancel them and a busy content
thread never delays them; so are keys typed into the address, find,
encoding and folder rows. The table's page keys, those it lists
without a modifier or with `Shift` alone (`Tab`, `Enter`, `Space`, the
arrows, `PageUp`, `PageDown`, `Home`, `End`, `Escape`, `/`, `?`), are
dispatched to a page listening for keys first, their td-web action
the default action a listener may cancel, as browsers treat focus,
scrolling and find keys; on a page that listens for none they act at
once. `Escape` is dispatched to the page only while td-web has nothing
of its own for it to stop or let go (the table's `Escape (page)` row:
a choice of files out, a load, pictures or fonts still to come, a save
fetching); while it has, `Escape` is the window's and never
dispatched, so no page keeps the person from stopping a load. While
one of td-web's own prompts waits (the prompt before a password goes
over plain `http`, the one before a form is sent again;
td-web/DESIGN.md §10, "Form controls"), every key is the prompt's,
taken on the window thread and never dispatched, so a page can
neither answer a prompt nor swallow the key that declines it. Keys a
focused field takes as text are the field's, as they are without
script.

A navigation the person starts is the person's only if its target is
the one the layout shown gave it: a link's `href`, or a form's
`action` and `method` and its submitter's `formaction` and
`formmethod`, resolved against the document's base URL, each as it
stood when that layout was made. One whose target a script changed
since, through those attributes, a `<base>` it inserted or changed, or
the form or submitter a control belongs to, is followed as a
navigation the document chose ("Navigation and windows"), not one the
person did.

An HTML anchor written by a script or with an edited href, target or
rel remains the document's choice even after a fresh layout. This
also applies to links under a changed base. td-web sends these with
public reach and without Strict cookies, even to the page's own site.

### Form state

The current td-js-web binding accepts host-admitted public page keys
and edits to plain text, search and checkbox inputs. Its budgeted
control table supplies the live value and checked state for script
and live selectors. On scripted pages td-web forwards these events
and uses immutable copies of the public values for paint, validation
and user-initiated submission. Public fields support required,
length and custom validity checks. A click may initiate a checked
same-origin public GET through requestSubmit. Script-created files
stay in the realm. Private controls, chosen files and the editor stay
with the browser. td-js-web/DESIGN.md, "Page keys and public edits"
and "Form validation and requests", and td-web/DESIGN.md, "Page
scripts", define this API and its limits.
The full integration below includes replacing td-web's form state.

A control's state (a field's value and its dirty flag, a box checked,
an option chosen, the files chosen) moves into the tree, where
script reads and sets it and td-page's controls read it to paint and
submit (td-page/DESIGN.md §1, `controls`); td-web's `forms.rs` state
becomes the tree's. The person's edits are applied to the tree in the
order they arrive, as tasks, so a script reading a field after the
person typed reads what they typed. Meanwhile the window paints each
edit over the snapshot shown at once, as it edits a field today, until
an update carrying it is installed, so typing into a field nothing
listens to keeps today's latency.

## Threads

td-web's render thread owns the DOM, style and layout. It lends
a single document's bindings to a site process for each operation.
The child runs script, including setup, callbacks and workers, and
waits for synchronous host calls. A forced layout cannot race a DOM
edit. The window paints, hit-tests, finds and copies from immutable
snapshots. A parked tab suspends dispatch. On eviction or loss of the
site process a kept page loses its script state.

## Memory

The window charges the live document, binding state and resource
queues to a 32 MiB child of the page budget inside PAGES. A laid
snapshot belongs to the page. The JS heaps have separate limits
in the site process. A page's 96 MiB limit covers compilation, shared
code and the heap. The heap shares 64 MiB with its module table,
which can take up to 32 MiB. A dedicated worker has an 8 MiB
heap and a separate 32 MiB table. A 128 MiB root covers all realms,
protocol storage and control structures. Retired heap slots still
count. See td-web/DESIGN.md §10 for the aggregate jail terms.

## Process model

One site is one scheme and host across ports. Use the admitted
document's final URL. Separate documents sharing a process still have
independent heaps and grants. The browser keeps the profile, cookie
jar, blocking, session bus, network, user input and rendering. The
site never chooses a document or grant for a host call.

The renderer supplies a unique document key and the current
cancellation flag for the duration of each job. It checks the route
on each call, lending only the current task's host. The
[binding transfer](../td-js/BINDING.md) copies values. The browser
keeps all DOM and layout handles. This lets existing rendering,
access checks and resource delivery operate on one tree without
copying fonts, images or paint lists across the channel. A failed
exchange never moves the VM into the browser process.

Each child is a fresh execution of the browser binary through the
[launcher](../td-web-content/DESIGN.md). It has no Wayland, fetch or
profile descriptors. It installs a computation-only filter before
starting the VM thread. The browser and child do not share memory.
See [site channels](../td-web/SITES.md) for cancellation and failure
handling. Four sites can be live. Evict the least recently displayed
site before opening a fifth. Both privacy transitions revoke all
routes and end their children. The separate td-web-site harness
exercises an alternative protocol with child-side layout and paint
commands. It is not part of the browser.

The browser integration (td-web/DESIGN.md, "Page scripts")
runs the script queue, pointer clicks, public key presses and edits,
timers, dedicated workers, Fetch, WebSocket and import replies.
Page tasks use 50,000 fuel per slice. After ten seconds in a task
the window offers Escape to stop the session. The warning alone
leaves script running. Network operations have separate timeouts.
The browser uses UTC. Page string compilation follows the document's
Content Security Policy. Workers keep string compilation disabled.
Scripted pages run inline classics and modules. On HTTPS the navigation thread
also gathers same-origin external scripts, anonymous integrity-pinned
classics from other HTTPS origins and same-origin static module
dependencies before code runs for the initial queue. With the person's
permission for this site, it also admits unpinned cross-origin
classics and CORS modules and imports under its HTTPS, policy and
response checks. Script-created elements can also load external
sources with this permission. These scripts
run in the page's realm with its rights. Dynamic imports and parser
async scripts use later worker tasks with the same page-wide limit
and module map. Browser Fetch admits all seven methods over public
HTTPS with CORS and per-hop preflight.
Kept pages freeze immediately while parked, pending the measured
background throttle. The browser enforces the script policy subset
in td-js-web/DESIGN.md before gathering any source or running code.

After a task and its microtasks, a session can skip publication for
edits confined to detached nodes (td-js-web/DESIGN.md, "Publication").
Published trees share unchanged blocks with the previous snapshot.
Geometry and computed style queries can measure the live tree
synchronously. A task can publish its final measurement when the
tree, controls, canvas and renderer inputs still match. A canvas-only
update can fit new pixels to the displayed layout when the published
version and host inputs match and there are no other pictures or
picture candidates. With unchanged markup and renderer inputs and
no canvases or other pictures, public input edits can reuse the
published cascade and geometry when no rule uses :placeholder-shown.
The renderer refreshes just the projected controls. Text changes
that preserve selector inputs,
node identities and tree structure can share the cascade. A short
counter update with identical scalar advances and source ranges can
also keep the layout (td-page/DESIGN.md, `pipeline::text_layout`).
General incremental subtree layout remains ahead.

### Measuring the process boundary

Run the ignored `td-page` test `pipeline::tests::measure_pages` in
release mode with `TD_WEB_CORPUS` set to `td-web/tests/fixtures`.
This measures static markup with cell metrics. It counts calls to
the paint sink on a 1920 by 1200 pane. It does not run the scripts.

| Input | Draws | In-memory draw bytes | Encoded bytes |
| --- | ---: | ---: | ---: |
| Reading queue | 101 | 6,464 | 3,115 |
| Study cards | 84 | 5,376 | 2,571 |
| 2 MiB of paragraphs | 593 | 37,952 | 18,973 |
| 5,000 universal rules and 5,000 paragraphs | 149 | 9,536 | 4,765 |

The last case fell back to the user-agent sheet. The paragraph case
held 79.1 MiB in its page budget when first laid. At 64 bytes per
`td_draw::Draw` on x86-64, retaining a maximum paint of 262,144
draws would cost 16 MiB. A full four-byte pixel surface for that
pane takes 9,216,000 bytes. The last column measures a second paint
encoded and validated in memory with td-page's paint::stream. A reply
uses 16 header bytes and 13 to 33 bytes per draw. The browser still
paints directly in one process. A process comparison also
needs font and image transfers, partial damage, scrolling, hit tests
and the cost of validating what the window accepts.

The separate td-web-site retained test measures a scripted page
at 400 by 300 with cell metrics. In a host release run the site
reserved 4.7 MB before the first load, including reusable paint
scratch. The reading queue held 7.8 MB after load and 7.9 MB after
a click. The synthetic 4,096-paragraph page held 12.8 MB and
12.7 MB respectively. These are site budget charges at rest.
They exclude the caller's wire buffers and process overhead.

A second release exercise ran the control thread and loaded two
documents in a single child with a 128 MiB root and a 56 MiB limit
per document. The table gives the largest kernel-reported resident
high water mark in KiB at each load reply across ten launches per
case. Both tabs loaded the same fixture in separate sessions.

| Document | First tab | Both tabs |
| --- | ---: | ---: |
| Reading queue | 9,408 | 11,676 |
| 1,024 paragraphs | 10,204 | 13,424 |
| 4,096 paragraphs | 13,236 | 19,672 |
| 8,192 paragraphs | 17,680 | 27,716 |
| 16,384 paragraphs | 26,628 | 44,232 |
| 32,768 paragraphs | 44,536 | 77,176 |

These figures exclude the window and any real fonts or images.
The child can consume more on later edits or under other workloads.
Neither measurement establishes a shipping ceiling.

## Security contract

Script is the page's, and gains nothing the page's markup does not
already have, but what this section grants it.

### Pages and frames

- A page's script reaches its own document only: td-web has no frames,
  `iframe` and `frame` laying nothing (td-web/DESIGN.md §10, "Out, and
  the security posture"), so there is no other document in reach and
  `window.parent`, `top` and `frames` are the page's own window.
- td-web's own pages, its history and bookmarks lists, its error and
  blocking notices, a source and a reader view's markup
  (td-web/DESIGN.md §6, "Pages of td-web's own"; §8, "Source", "Reader
  view"), never run script: they are parsed with the scripting flag off
  and no script element on them is run.
- `:visited` stays unmatchable, so no style or geometry reveals the
  history.
- A file input's `value` currently exposes only the first synthetic
  file's name with `C:\fakepath\` before it, or the empty string.
  A script would read a chosen file's bytes only
  through the File API, when that breadth lands, and only of the files
  the person chose in td-portal's chooser for that input.
- The clipboard is read only from a paste the person made, through that
  paste event's data; a script writes it only under user activation.
- A password field keeps its text from every script, the page's own
  and another site's, on `https` as on any other page: its `value`
  reads empty, a `FormData` of its form leaves it out, a change of its
  `type` does not reveal it, the key, input, `beforeinput` and
  composition events of typing into it carry no key or data, and a
  paste into it carries no `clipboardData`, the text still pasted into
  the field. Only a submission of its form sends the text. A script
  that a supplier's break-in put on the page so reads no password. It
  can still change where the form is sent, unless the policy's
  `form-action` forbids it, or draw a field of its own. The
  owner chose this guard even for HTTPS sign-in pages that then fail
  because they submit the password by script. The guard also keeps from script what
  td-web's prompt before an `http` password submission guards
  (td-web/DESIGN.md §10, "Form controls"). It follows the
  person's text, not the field's `type`: text typed or pasted into a
  field while it is a password stays kept from script, and counts as a
  password's for that prompt, whatever its `type` is later changed to,
  until the field's value is replaced. A field made by cloneNode or
  importNode never takes private text or chosen files from the source,
  even when copied as part of a larger tree.
- That prompt is judged as a submission is sent, by the form's state
  then: its controls, wherever a script moved them, and its target
  from the `action`, `method`, `formaction` and `formmethod` a script
  left, resolved against the base URL then. It holds for a submission
  a script starts (`submit()`, `requestSubmit()`, a synthetic click)
  as for the person's, and only the person's `Enter`, taken on the
  window thread ("Events and input"), sends it. A script's own requests
  from an `https` page go over `https` alone, mixed content being
  refused ("Fetch"). What a script sends in a navigation's URL
  it built, or draws as a field of its own making, is outside that
  guard, as it is in every browser.
- The scripting flag is off for a site the person turned script off
  for, its `noscript` content shown, as for every page while script is
  off. `Ctrl+Shift+J` changes that preference for
  the final scheme and host in the window's current mode
  (td-web/DESIGN.md, "Page scripts"). It cannot enable scripting in
  a window started with `--no-script`.

### Navigation and windows

A navigation a script starts (setting `location`, a form's `submit()`,
a synthetic click on a link, `history` traversal) is chosen by the
document, not the person (td-web/DESIGN.md §4, "Reach"): its cookies go
in the cross-site context, never `Strict`, unless its target is the
page's own site and the link has no script edits. An edited link
always uses `public` reach. Other requests use `public` unless they
stay on the page's host and the page itself was answered from a
local-network address
("Fetch", "Reach"). `window.open`, and anything else that opens a tab,
needs the page's transient user activation; without it nothing opens.
A tab so opened is opened without an opener: `window.open` returns
`null`, `window.opener` is always `null`, a link's `target=_blank`
implies `noopener`, and no `postMessage` crosses between tabs, so no
script reaches another tab's document. `history`'s
`pushState` and `replaceState` change the tab's entry only within the
page's origin. `alert`, `confirm` and `prompt` show nothing at first,
answering as a dismissed dialog does (`false`, `null`), and the page's
script notes count them.

### Cookies

`document.cookie` shows the page's own site's cookies as a same-site
request would carry them, without `HttpOnly` ones, which stay HTTP's
alone (td-web/DESIGN.md §6, "Cookies"); the jar records `HttpOnly`, and
the profile's rows a bit for it, before any script runs
(td-web/DESIGN.md §6, "Kept between runs"). A cookie script writes is read
by the same 6265bis parser and kept under the same caps, prefixes and
`Secure` rules as a `set-cookie` header, through 6265bis's non-HTTP
path: an `HttpOnly` attribute it names drops the cookie, and it never
replaces an `HttpOnly` cookie of the same name, domain and path. It is
never a third party's: td-web still keeps no third-party cookie, so a
script from another site running in the page reads the page's cookies,
as the page's own does, and its requests to its own site send and keep
none ("Fetch").

The td-web host grants this binding on admitted scripted documents.
Script writes take one line of up to 8,176 UTF-8 bytes and
take effect in the live jar. Reads allow up to 48 KiB of complete
cookie pairs. The host batches profile
changes per script queue or task (td-web/DESIGN.md §6).

### Storage

`sessionStorage` is per tab and origin, in memory, gone with the tab.
`localStorage` is shared by origin in memory for the run. Only
committed IndexedDB data persists in the profile under the storage
grant (td-web/DESIGN.md §6). Each origin's storage is bounded
(5 MiB of keys and values in UTF-16, as browsers bound it), and all of
it by a term of the jail's sum ("Memory"). `Ctrl+Shift+Delete` forgets
every origin's storage with the cookies. While the window is private
its storage is its own, empty when the window is made private and gone
when it is made so no longer, as its private cookie jar is
(td-web/DESIGN.md §6, "Private windows").

The in-memory backend and bindings are available to a host granting
the document its origin, tab and ordinary or private backend
(td-js-web/DESIGN.md, "Web Storage"). They copy raw UTF-16 through
the binding, independent of the DOM's UTF-8 conversion. The browser
grants storage to scripted pages, using the final document
origin (td-web/DESIGN.md §6, "Storage").

The same grant includes the IndexedDB subset
(td-js-web/DESIGN.md, "IndexedDB"). It shares the origin's quota.
The ordinary browser profile persists committed databases under
the additional limits in td-web/DESIGN.md §6. One content-thread
task runs one transaction, with changes staged until commit.

### WebSocket

A scripted HTTPS page with the Fetch grant and no
enforcing CSP may open same-origin WSS connections. Match the exact
host and port, require public reach and check the socket URL against
the page's blocking policy. Only the fetch service speaks to the peer.
Allow no redirects, cookies, custom headers, extensions or subprotocols.
No worker has this grant.

Four socket workers per window have their own slots. Each script
session has at most four channels with bounded whole messages
(td-js-web/DESIGN.md, "WebSocket host interface"). Delivery uses
tasks on the same render lane as timers. The window cancels the
connections when the page leaves the foreground or its script stops
(td-web/DESIGN.md §10, "Page scripts").

### Fetch

The following describes the target Fetch and XMLHttpRequest policy
for td-web's fetch threads and service (td-web/DESIGN.md §4). See
the end of this section for the implemented subset.

- CORS: a request to another origin sends an `origin`, a non-simple one
  is preceded by its `OPTIONS` preflight, and a response another origin
  sent without the access its headers must grant is withheld from
  script, as Fetch has it.
- Credentials are the page's own origin's alone: a request to another
  origin, even of the page's site on another port, sends and keeps no
  cookie whatever its `credentials` asks (a documented departure,
  stricter than the site rule td-web's subresources follow,
  td-web/DESIGN.md §6, "Cookies").
- Reach: every script request is `public`, but a same-origin request
  from a page reached on the local network keeps that page's reach, so
  a device's page can talk to its own device. A page is reached on the
  local network only when the fetch service reports that its own
  answer came from a private or shared address, one a `public` request
  would have been refused (applications/updates.md, "td-mail and
  td-news", "The fetch service"), never because its navigation was not
  asked `public`; and each request it keeps that reach for is answered
  only from that same address, the service refusing one whose name now
  resolves elsewhere. So a site the person typed cannot rebind its name
  to a device on the network, nor one device's page to another device,
  and read it as its own origin.
- Fetch's forbidden request headers are dropped, and a response's
  `set-cookie` never reaches script; td-web's jar keeps it only from a
  request to the page's own origin whose `credentials` sends cookies
  (`same-origin`, the default, or `include`), the requests the rule
  above sends them on, and from none other.
- A classic `<script src>` without `crossorigin` is a subresource, its
  cookies sent and kept by td-web's subresource rule (td-web/DESIGN.md
  §6, "Cookies"), as a sheet's are. One with `crossorigin`, and a
  module script, is fetched in CORS mode under the two rules above:
  `anonymous` and a module's default send cookies to the page's own
  origin alone, and `use-credentials` sends them no wider.
- Methods: `GET`, `POST`, `HEAD`, `PUT`, `DELETE`, `PATCH` and
  `OPTIONS`, which the fetch service serves for td-web's script
  (applications/updates.md, "td-mail and td-news", "The fetch
  service"); every hop's redirect is td-web's to follow
  (td-web/DESIGN.md §4, "Redirects are td-web's").
- Redirects are judged hop by hop, as Fetch has them, and the rules
  above apply to each hop by its own URL: a hop to another origin
  than the page's sends and keeps no cookie. Once a chain has left the
  page's origin, the rest of it is cross-origin whatever its later
  hops' URLs, as Fetch's tainted origin makes it: CORS applies to the
  response, and the `origin` sent after a hop that left the page's
  origin is `null`; a `<script src>` fetched without CORS that left
  the page's origin is muted as one of another origin ("Script
  execution"); and the local reach above is not kept past the first
  hop off the page's own origin, so a redirect cannot carry it to
  another host.
- A script request takes a subresource slot (td-web/DESIGN.md §10,
  "Slots") as a sheet does, at most `SCRIPT_SLOTS` (4) of the eight at
  once and counted with pictures and fonts toward their six, so two
  always stay for the next page's sheets, each hop under
  a `deadline` of `SCRIPT_WAIT` (30 s, initial), a long poll answered
  past it failing as a network error; its response body is bounded as
  a subresource's is, and a `<script src>` body is at most
  `MAX_SUBRESOURCE` (4 MiB). The body a request sends (a string,
  `FormData`, `URLSearchParams` or bytes) is at most `MAX_FORM_BODY`
  (1 MiB), as a form's is (td-web/DESIGN.md §10, "Form controls"),
  charged together with its reply to its slot's share of the bodies
  (`MAX_SUBRESOURCE`, td-web/DESIGN.md §10, "Memory"), so a script's
  uploads add no term to the jail's sum; a longer one fails as a
  network error before anything is sent. A synchronous
  `XMLHttpRequest` is refused. Mixed content is refused at whichever
  hop it appears; no request sends a `referer`, and
  `document.referrer` is empty.
- A page's fonts, which td-web fetches without CORS while no script
  runs (td-web/DESIGN.md §10, "Web fonts"), are fetched in CORS mode
  on a page script is on for, whether or not any of its script has
  run (not one whose policy's `sandbox` runs none, "Content Security
  Policy"), with credentials `same-origin`, as CSS Fonts 4 has it: a
  font of another origin, even of the page's site, sends and keeps no
  cookie, and one that does not grant the page's origin fails as one
  that does not load, its text in the next source, so script measures
  no glyph of a font its origin withheld.

td-js-web's opt-in fetch queue implements the asynchronous handoff
and response task (td-js-web/DESIGN.md, "Asynchronous Fetch"). The
host applies policy, deadlines and the shared slot limits. td-web
currently grants public HTTPS under the CORS and preflight rules
in td-web/DESIGN.md §10. The host validates the script's headers,
asks for each non-simple field at every cross-origin hop and
returns only the filtered fields of the final response. Local
reach remains to come. The bridge subtracts the request upload
from the maximum reply size.

### Timing

`Date.now` and `performance.now` are coarsened to 1 ms. There is no
`SharedArrayBuffer` or `Atomics.wait`. The opt-in dedicated workers in
td-js-web run cooperatively on the content thread, sharing no JS heap
or memory and exposing no higher resolution clock.

### Content Security Policy

The handler directives below describe the target policy. Handler
attribute text stays inert in the current binding, including when
a page would permit it.

td-web reads a page's `content-security-policy` header and its `<meta
http-equiv>` policy and enforces, as CSP3 has them:

- `script-src-elem` for script elements and `javascript:` URLs, and
  `script-src-attr` for inline event handlers, each falling back to
  `script-src`, then `default-src`;
- `script-src` (nonces, SHA-256, SHA-384 and SHA-512 hashes, `'unsafe-inline'`,
  `'unsafe-eval'`, `'strict-dynamic'`, and `'unsafe-hashes'`, which
  lets a hash allow a handler) for both, and for every string compiled
  as code: `eval`, `new Function`, and a string given to `setTimeout`
  or `setInterval`. Each policy with an effective `script-src` or
  `default-src` must include `'unsafe-eval'` in the applicable list.
- `connect-src` for `fetch` and `XMLHttpRequest`, falling back to
  `default-src`;
- `base-uri`: a `<base>` whose URL it does not allow leaves the
  document's address as its base URL;
- `form-action`: a submission whose target, or a redirect's, it does
  not allow is not sent;
- `upgrade-insecure-requests`: what the page asks over `http`, its
  forms and links to its own host among it, is asked over `https`.

A directive that governs script and td-web does not enforce
(`require-trusted-types-for` and `trusted-types`, until Trusted Types
lands) fails closed: the page runs no script, as if script were off
for it, rather than run script its policy meant to restrict (a
documented departure). A directive td-web does not know is read past,
as CSP has it, so one CSP adds later that governs script joins this
list, or those enforced, in the landing that teaches td-web its name.
Every policy a page is given, each header and each `<meta>`, is
enforced, as CSP has it: a script, a connection, a base URL or a
submission is allowed only if every policy allows it, never the last
one alone. A header's `sandbox` without both `allow-scripts` and
`allow-same-origin` runs no script on the page, as if script were off
for it: with `allow-scripts` alone a browser runs the script in an
opaque origin, which td-web does not model, so it runs none rather
than run it in the site's own origin, with its cookies, storage and
same-origin reach (a documented departure). A `sandbox` in a `<meta>`
policy is ignored, as CSP has it. td-web never sends a report:
`report-uri` and `report-to` are read past, and a
`content-security-policy-report-only` policy is neither enforced nor
reported.

### Blocking

Blocking (td-web/DESIGN.md §4, "Blocking") checks a `<script src>` as
kind `script`, Fetch and XMLHttpRequest as `xmlhttprequest` and WSS
as `websocket`. A blocked script fires its element's `error` event
and never runs. With
script, element hiding (td-web/DESIGN.md §11, "Blocking beyond
requests") matters more, since scripts fill a page's ad slots in place.

### To come

To come, open from the design's last review, each to be settled by the
landing that builds its part:

- CSP gives a `javascript:` URL to `script-src-elem`, where CSP3's
  inline check gives it to `script-src-attr`, so a policy allowing one
  and refusing the other fails open; and a `javascript:` navigation a
  script starts (`location`, a synthetic click) is not yet specified.
- The password guard names the reads it hides; constraint
  validation (`pattern`, `minlength`, `checkValidity()`, `validity`,
  `:valid`) and the selection and range APIs on the guarded field are
  to see the empty value too, only a submission reading the text.

## Testing

`cargo test` stays offline: each crate's tests are hand-written
fixtures, each citing the specification section it holds, as td-html's
do (td-html/DESIGN.md, "Test contract and work order").

- **test262** is a separate, explicitly invoked offline check against
  the upstream pin in TEST262.md. Ordinary tests check runner behavior
  and ledger structure without the corpus.
  Only the test build loads the corpus (TRUST.md, "Pinned upstream
  data"). Its host supplies `print`, `$262.global`, `$262.evalScript`
  and `$262.gc`. `$262.detachArrayBuffer` detaches mutable ArrayBuffers
  and rejects other receivers. The async harness reports `$DONE` through print.
  The runner checks for one successful async completion after the
  promise queue drains. For modules it checks the Module goal, resolves
  fixtures within the corpus and distinguishes resolution errors from
  runtime errors. Cases tagged for
  deferred imports, import attributes, source phase imports or explicit
  resource management remain counted separately without parsing. It skips
  `intl402`, `staging` and the features excluded in "Scope". Each file and mode
  has a committed expectation. Both gains and losses fail the check
  until reviewed. An engine fault always fails it.
- **Fuzzing**, by generators td writes, seeded: grammar-based programs,
  mutations of test262's tests, and parse-print-parse round trips. The
  checks run each with fixed seeds; longer runs are by hand, in agent
  scratch.
- **Self-differential**: the same programs give the same output with
  inline caches on and off, with a collection at every safepoint, and
  compiled lazily and eagerly. As built, seeded random programs of the
  core subset run whole with caching on and off, in slices
  of a few fuel resumed to the end,
  and collecting at every safepoint with the heap verified, to one
  output; and corrupted bytecode (random bytes and table entries) is
  refused by the validator or, accepted, runs to some end under a fuel
  bound, never a panic.
- **Goldens** for what test262 does not cover (Annex B corners, an
  error's `stack`, the bindings' behaviour) are committed outputs a
  human recorded from browsers; no foreign engine runs in a check.
- Real pages are a corpus in agent scratch only, never committed, as
  td-layout's is (td-layout/DESIGN.md §6).

## Stages

In order, each one or more landings with its own review, sized in lines
of Rust with their tests; the mutable tree runs beside the first three:

- **The core subset**, 20 to 30 thousand: lexer, parser, compiler,
  validator, interpreter with fuel, frames and suspension, the
  collector, strings and numbers, functions and closures, objects and
  arrays, exceptions, and the basic built-ins; the test262 runner and
  its expectations. Its parts land in this order: the lexer, the
  parser, the values and heap with the collector (what the compiler's
  constants and the interpreter's registers are made of), then the
  compiler, validator and interpreter together (each needs the others
  to be tested), and the built-ins.
- **The rest of the language**, 20 to 30 thousand: classes, generators,
  async functions and promises, destructuring and spread, symbols and
  iterators, Proxy and Reflect, modules, strict mode's remainder and
  Annex B.
- **The library**, 20 to 25 thousand: `RegExp` over td-ecma-regex,
  `Date`, the collections and weak ones, typed arrays and
  `ArrayBuffer`, `BigInt`, the en-US `toLocale*`.
- **Performance and hardening**, 8 to 15 thousand: shapes and inline
  caches, incremental marking, the fuzzers' and differentials' findings.
- **The mutable tree and its update pipeline**, 10 to 20 thousand,
  beside the core subset, the rest of the language and the library:
  td-html's mutable document and fragment parser, snapshots, the
  content thread, forced layout.
- **Bindings and integration**, 35 to 60 thousand: td-js-web's DOM,
  events, timers, fetch, cookies, storage, CSP and blocking kinds in
  td-web, a per-site script toggle
  (`Ctrl+Shift+J`, for the session, as `Ctrl+Shift+B` turns blocking
  off), the key that stops a slow script, and the budget terms
  ("Memory").
- **Incremental restyle and relayout**, 15 to 30 thousand.
- **Breadth**, 50 to 100 thousand and more: the rest of the platform
  pages expect (canvas, the File API, workers, media, WebSocket,
  `IndexedDB` and the like), each its own amendment.
- **Per-site processes**, 10 to 20 thousand ("Process model"),
  in use for both ordinary and private browsing.

## Departures

Collected from above, each a documented departure from the
specifications or from browsers: a lone surrogate written into the DOM
becomes U+FFFD; a tree edit past depth 256 is refused; a CSP
`sandbox` allowing scripts but not the same origin runs none, and
neither does a policy with a script directive td-web does not
enforce; every classic script runs as if `defer`, and `document.write`
does nothing; `toLocale*` answer as en-US whatever the locale, and
`localeCompare` compares code points; a `MutationObserver` past
`MAX_RECORDS` in one task is told only of the records kept; a
`javascript:` URL typed or pasted into the address row runs nothing;
wheel and touch listeners are always passive, and `Escape` reaches a
page only while td-web has nothing of its own to stop; a password
field's text is kept from script, whatever its `type` becomes, so a
page that sends it by script cannot; a script request's body past
`MAX_FORM_BODY` fails; a cross-origin request carries no cookie
whatever its `credentials`, and no request a `referer`; a synchronous
`XMLHttpRequest` is refused, and a script request past `SCRIPT_WAIT`
fails; `localStorage` lasts the run alone at first; `alert`, `confirm`
and `prompt` show nothing at first; no CSP report is sent, and a
report-only policy is not read. The engine rejects syntax listed as
pending under "Parser". The bounds above (`MAX_SOURCE`,
`MAX_STRING`, `MAX_FRAMES` and the rest) are the implementation limits
the specifications leave to an engine.
