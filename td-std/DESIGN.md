# td-std

td-std is the facade a `no_std` td library names for heap types. Its
production surface is limited to `core` and `alloc`. An operation that
needs `std` belongs in a caller or a separate adapter crate.

## Why libraries are no_std

A library that names no `std` cannot open a file, dial a socket, read
the environment, spawn a process, sleep or read a clock behind its
caller's back: its inputs and effects are what its signature says. That
is what td wants of parsers, codecs, layout and other pure computation.

Review checks three conditions that let the compiler enforce this boundary:

- its crate root carries `#![forbid(unsafe_code)]` (unsafe reaches the
  system through `asm!` or `extern "C"`), and no production module of
  it declares `extern crate std`;
- its dependencies are other crates that keep these conditions, td-std,
  td-math (core arithmetic with the instruction boundary in UNSAFE.md
  §31), or td-alloc (fallible allocation with the heap ownership
  boundary in `unsafe/td-alloc.md`);
- it takes what it needs of the system (a clock, a reader, an admission
  callback) from its caller as a parameter or trait.

td-std and td-alloc build without std. Both use `core` and `alloc`, and
td-alloc uses pointer-width atomic compare-and-exchange for shared
budgets. A binary that uses the heap needs a global allocator. Float
operations that `core` lacks can come from td-math, as in td-layout and
td-svg.

The rule is "where possible". A binary, or a crate whose job is I/O,
threads, time or the filesystem, stays on std. A new library crate
starts `no_std`. An existing std library converts as its own increment,
when someone takes it up; an unrelated fix to it does not require the
conversion. "std-only" elsewhere in td's documents (principle 2,
DEVELOPMENT.md) means "no external dependency", not "not no_std".

## Shape of a consumer

```rust
#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

use td_std::prelude::*; // Vec, String, Box, ToOwned, ToString, vec!, format!
use td_std::collections::BTreeMap;
```

Production code uses `core::` for what `core` has (`fmt`, `ops`, `mem`,
`iter`, `error`, `str`, ...) and `td_std::` for heap types. Test builds
keep std, so tests may use it freely while production stays confined.
A crate that allocates nothing needs no td-std dependency: `no_std` over
`core` alone is the strongest form.

Cargo features are not available to switch std on and off (DEVELOPMENT.md,
"Crate manifests and locks"), so a crate is `no_std` outside tests or it
is not. A consumer compiled by `#[path]` into another crate, or by
direct `rustc` without Cargo, must resolve its heap imports in that
build too. The safe helpers in `td-alloc/src/lib.rs` use only
`collections::VecDeque`, `string::String` and `vec::Vec` from td-std.
The engine provides those names with its `alloc as td_std` alias.

A mounted file cannot carry `#![no_std]`, which only a crate root
may, so a library other crates mount keeps its code in a file its
`lib.rs` declares and they mount, and `lib.rs` holds the crate-level
attributes. td-encoding is one: its `encoding.rs` names heap types as
`td_std::string` and `td_std::vec`, and td-luks and td-firstboot,
which mount it, depend on td-std. The evaluator mounts it too, but its
workspace takes no crate beyond its own, so it names `alloc` as
`td_std`; that holds only while the file names nothing of td-std but
alloc's `string` and `vec`, which td-encoding's tests pin. td-regex is
another: td-txt mounts its `regex.rs` and depends on td-std, and its
recipe builds td-std's rlib first. td-inflate is a third: td-util,
td-png and td-compositor's tests mount its `gzip.rs` and depend on
td-std, and the engine names `alloc` as `td_std` for it as the evaluator
does for td-encoding, which holds while the file names nothing of td-std
but `format`, `string` and `vec`, as td-inflate's test pins; td-util,
td-png and td-compositor also mount its DEFLATE encoder `deflate.rs`,
held by the same test to `vec` alone.
td-png is a fourth: td-compositor mounts its `encode.rs`, and with it
td-inflate's `deflate.rs`, so td-png's `no_std` build holds both to no
std, and td-compositor and td-util depend on td-std. td-font is a fifth: the
compositor mounts its `sfnt.rs` with td-std linked, and the evaluator
names `alloc` as `td_std` for it, which holds while the file names
nothing of td-std but `vec` and `sync` (`Arc`, its `FaceBytes`), as
td-font's test pins. td-coverage is a
sixth, the same way: the compositor and the evaluator mount its
`coverage.rs`, `atlas.rs` and `face.rs`. Their source tests pin
`vec::Vec`, `collections::BTreeMap` and `sync::Arc`.
The compositor’s bitmap reader is also mounted by the evaluator and
by td-widgets. The latter pins its `string::String` and `vec::Vec` imports.
The shared Wayland wire codec uses the td-std prelude in the compositor
and td-widgets. Both supply td-alloc as `crate::allocation`.

`td-civil` accepts TZif bytes from its caller. The compositor and time
service mount its `tzif.rs` with td-std linked, and the recipe library
provides `alloc` as `td_std` for its `vec::Vec` import. `td-civil-std`
reads the system clock and loads the local timezone into a byte buffer
supplied by the host application. If the file exceeds the buffer or the
TZif limit, the adapter returns UTC.

## Exports

- `borrow`, `boxed`, `rc`, `string`, `sync`, `vec`: `alloc`'s modules,
  unchanged. `sync` is alloc's (`Arc`, `Weak`); it has no locks. `vec`
  is also the macro.
- `format`: alloc's macro.
- `collections`: alloc's B-tree maps and sets, `VecDeque` and
  `TryReserveError`. std's hash maps are not exported: their default
  hasher seeds from the operating system.
- `prelude`: the heap names std's prelude brings.

Every export is the std type itself, so values cross to std callers and
into td-alloc's helpers unchanged.

The crate's test holds that its production source names no `std` in any
form (a path, `extern crate`, a rename or a re-export) and that the
crate is that one file, with no out-of-line module, `path` or
`cfg_attr` attribute, `include!`, or dependency.

## Allocation

The facade grants no allocation policy. A consumer's heap use is
governed by td-alloc (`td-alloc/DESIGN.md`, "Caller-supplied storage").
