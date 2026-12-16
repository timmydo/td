# ECMAScript regular expressions

td-ecma-regex is the shared compiler and ordered backtracking matcher
for ECMA-262 §22.2. It is a no_std library using core, td-alloc and
td-unicode. A caller supplies a budget for all storage and a work
callback to both compilation and matching. Refusal stops the operation
with Error::Fuel. Storage errors retain their td-alloc cause. Syntax,
pattern size and internal consistency errors are distinct.

## Input and output

Patterns are UTF-16 and limited to 65,536 code units. A compiled Program
owns its nodes, class tests, names and string operands. Flags parse the
eight supported letters in any order, reject duplicates and exclude
simultaneous u and v. Captures include slot zero for the whole match.
Names are decoded identifiers, in source order. Each name is unique.

Program::find reads a Latin-1 or UTF-16 subject from a caller-specified
code unit offset. The caller chooses sticky or searching execution and
owns lastIndex, iteration and empty-match advancement. Results are
half-open code unit spans in the caller's Scratch. A missing capture
differs from an empty capture. Scratch is reusable after a match, miss
or error and retains no input references. A miss or error clears all
results. The matcher can consume a surrogate pair as a single code
point under u or v. Lone surrogates remain matchable.

## Execution

An explicit compiler stack builds linked alternatives. A counting pass
disambiguates forward references from legacy octal escapes. Lookbehind
reverses the term links in each alternative and reads input backwards.
Nested lookarounds independently select their direction. A quantifier
stores bounds and preference without unrolling. Capture spans owned by
a quantified term are cleared on re-entry. Once its minimum is met, an
empty iteration fails and may backtrack to other choices inside the term.

The matcher keeps three budgeted histories. A choice records the next
state and lengths of the open group history and capture undo log.
Failure restores those lengths and capture contents. Before saving a
repeat's exit or trying a lazy continuation, the VM checks any
immediately following start or end anchor at that position. An
impossible exit takes no choice storage. A successful lookaround
removes its internal choices. A negative lookaround saves a
success continuation before its body and discards it on success of the
body. Neither pattern depth nor matching depth requires native recursion.
Every transition, undo step, class test, input comparison in a reference
or string, and nontrivial capture clear checks the work callback.

## Character classes

A postfix program evaluates class membership with an explicit value
stack. Unicode sets support union, intersection, subtraction, nested
classes and finite string alternatives. Candidate lengths are tried
longest first. Legacy case matching uses the single-unit uppercase
canonicalization with the non-ASCII to ASCII exclusion. The Unicode
modes use simple folding. td-unicode enumerates the inverse mappings
of the input's canonical value. Membership tests therefore have bounded
cost even for large ranges. For negated properties u complements before
case closure and v complements after case closure.

Unicode property escapes match exact ECMAScript property names and
aliases in td-unicode. Both Unicode modes support general categories,
scripts, script extensions and binary properties of code points. Only
v admits properties of strings. Multi-code-point emoji contribute
their lengths alongside class string alternatives and are matched in
forward order even during lookbehind. A string property cannot be
complemented directly. A negated class is valid only when its set
expression cannot contain strings.
