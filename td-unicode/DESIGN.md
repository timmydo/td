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
