# Shared Unicode 17 tables

td-unicode is a `no_std` library over core. Its production lookups use
immutable tables and fixed scalar storage, without allocation or a
runtime dependency on upstream files. Callers own any work budget.

[UNICODE.md](../td-mime/UNICODE.md) owns the data pins, Unicode License
V3 notice and offline regeneration contract for all consumers. The cold
examples share their verifier and generator with the integration tests.
The complete canonical decomposition returned by `decompose` has one
to four scalars in source order. The caller orders combining classes
and applies canonical pair composition with blocking, as td-mime does
through td-nfc. Hangul decomposition and composition are algorithmic.
Simple lowercase maps one scalar to one scalar. A compiled mapping
outside the generated bounds returns `InvalidTable`. Noncharacter
classification uses the scalar value directly.

For line layout, `line_break` returns the Unicode 17 Line_Break
property before any resolution by Unicode Standard Annex #14.
The table keeps one entry per change of value in scalar order,
with XX in gaps. The caller applies the rules and CSS tailoring.

For assigned scalars `bidi_class` returns UnicodeData's Bidi_Class.
Other scalars default to L. The table omits L and merges contiguous
ranges of the same class. `arabic_forms` inverts the single-scalar
isolated, final, initial and medial compatibility mappings. A missing
form stays absent. Callers decide run order and joining.

`normalization_decomposition` returns the full recursive mapping for
canonical or compatibility normalization, with room for 18 scalars.
The compatibility table stores only mappings that differ from their
canonical counterpart. The default uppercase and lowercase mappings
expand to at most three and two scalars respectively. They are
unconditional. Callers decide Final_Sigma from Cased and Case_Ignorable.
Simple folding uses statuses C and S in CaseFolding.txt. ID_Start,
ID_Continue, White_Space and space separators are Unicode properties.
Consumers apply their own grammar additions and exclusions.

`regexp_equivalents` enumerates one canonical value and all sources
mapping to it. The inverse indices are sorted by the canonical value
then source. Unicode modes invert simple folding. Legacy matching
inverts single UTF-16 unit uppercase after excluding non-ASCII sources
with ASCII results.

`RegExpProperty::parse` searches exact ECMA-262 aliases. Intervals
are closed and ordered, with duplicate sets sharing storage. General
categories include surrogate code points. A script defaults to Unknown
and its extensions default to the Script value except where explicitly
overridden. The emoji properties share a sorted pool of multi-code-point
strings. Each property carries the mask and possible lengths for its
sequences, with a maximum of ten code points. Single-code-point emoji
use the interval representation. The pool is strictly ordered under
simple folding too, checked pairwise in the corpus test, so both
comparisons can binary-search the same sequence index.
