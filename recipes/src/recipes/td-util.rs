use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// td-util — target-built static multicall for td's diagnostics userland.
//
// This recipe compiles the td-util CRATE's binary source (`src/main.rs` plus its
// sibling modules) into a statically-linked target ELF. The sources are embedded
// via `include_str!` so the lintable/testable crate and the shipped binary are
// ONE source of truth and cannot drift; the path escapes the
// `recipes/src/recipes/*.rs` catalog glob, so it is not itself a recipe module.
//
// SCOPE: the applets that must run where uutils' coreutils cannot. Two kinds.
// `clear`, `which`, `free`, `ps`, `dmesg`, `hwcheck`, `less` and `reset` are names uutils does not
// provide at all, and get `/bin` symlinks — `less` not quite: uutils has a pager
// behind a feature flag that compiles a crossterm stack in, which is a dependency
// this image does not take, so busybox was being carried for `more` alone.
// Both checksum applets use td-primitives, avoiding the uutils checksum closure.
// `cat`, `chmod`, `chown`, `ln`, `mkdir`, `printf`, `readlink`, `rm`, `sleep` and
// `test` it DOES provide — dynamically linked, which the pre-pivot initramfs has no
// loader for and which `/etc/rootcheck` must not depend on, since reporting a broken
// runtime closure is its job. `mv` joins them for td-jail-test's jailed foreign
// runtime, where /td/store is not mounted. Those eleven carry no `/bin` name here
// (uutils owns them and the farms are disjoint) and are reached as `td-util <applet>`.
//
// A third kind replaces busybox in the build graph: find, xargs, cmp, diff,
// od, uname, gzip/gunzip/zcat, cpio and gen_init_cpio. They are served by `td-util <applet>` like the
// eleven above. The image also exposes /bin/find and /bin/uname.
// `find` and `xargs` are the retired
// findutils words, so the ladder guard's TOOL_PROVIDER_BODIES names the three
// bodies that serve them. main.rs's `#[path]` includes, ENGINE below, are
// staged at the checkout's layout.
//
// The three terminal ioctls of the pager and reset, and flock's lock and descriptor
// inheritance calls, are covered by UNSAFE.md, td-util and the crate's
// confinement tests.
//
// system-x86-64 packs td-util into the real root AND both initramfs cpios, routes
// the /bin names in TD_UTIL_APPLETS here, including true and false, and calls the others as
// `td-util <applet>` where it used to call `busybox <applet>`. The greeter runs each
// by its /bin path and emits TD_UTIL_RUNTIME_MARKER only if every probe passes, so
// `td-recipe-eval native-boot-system` re-proves the whole
// farm on every boot — including the /proc and /dev/kmsg applets whose legs below
// are skipped when the build sandbox lacks /proc. That oracle is operator-run (td-vmm
// is absent from the host-free gate sandbox), so it is a release gate, not a
// per-change one. Same staging td-sh follows.
//
// Why mesboot-style (rustc invoked directly) rather than `Recipe::rust`, and why
// static: identical to td-sh/td-kexec. A diagnostics tool that cannot run when
// the dynamic closure is unreachable is worthless precisely when it is needed,
// so the replacement is a static ET_EXEC with an EMPTY runtime closure — which
// the cargo target-Rust path cannot produce (it only knows the dynamic /td/store
// link). `+crt-static` pulls libc.a/libm.a and `relocation-model=static` yields a
// classic ET_EXEC with no PT_INTERP. The linker is td-link.
//
// The actual static link needs the full target toolchain (no target rustc in
// the loop sandbox); the sibling td-util-test carries that build+assert check.
//
// The crate root (`main.rs`) declares each sibling module with `mod NAME;`, so a
// single `rustc src/main.rs` pulls them all in — but only if every module file is
// present next to it in {src}. `modules_match_the_mod_lines_in_main_rs` holds the
// two in sync: a module named but not embedded is a build that fails only in the
// heavy recipe leg, minutes after a `cargo test` that stayed green.
//
// Every source below is written out with a WriteFile, which the ladder
// `no_bootstrap_step_invokes_host_find_or_xargs` guard scans as a command
// surface. A `.rs` body is read only INSIDE its string literals, so an
// identifier like `Iterator::find` is free; what must not appear is a bare
// `find`/`xargs` in a LITERAL, which reads exactly as a command name would.
// That guard's roster exempts named reviewed bodies from even that, and none
// of td-util's is on it.
const MAIN_RS: &str = include_str!("../../../td-util/src/main.rs");

// (module basename, source text). rustc resolves `mod NAME;` to `{src}/NAME.rs`.
const MODULES: &[(&str, &str)] = &[
    ("date", include_str!("../../../td-util/src/date.rs")),
    ("system", include_str!("../../../td-util/src/system.rs")),
    ("filelist", include_str!("../../../td-util/src/filelist.rs")),
    ("identity", include_str!("../../../td-util/src/identity.rs")),
    ("accounts", include_str!("../../../td-util/src/accounts.rs")),
    ("numbers", include_str!("../../../td-util/src/numbers.rs")),
    ("filters", include_str!("../../../td-util/src/filters.rs")),
    ("sections", include_str!("../../../td-util/src/sections.rs")),
    ("text", include_str!("../../../td-util/src/text.rs")),
    (
        "environment",
        include_str!("../../../td-util/src/environment.rs"),
    ),
    (
        "pathnames",
        include_str!("../../../td-util/src/pathnames.rs"),
    ),
    ("moves", include_str!("../../../td-util/src/moves.rs")),
    ("links", include_str!("../../../td-util/src/links.rs")),
    ("truth", include_str!("../../../td-util/src/truth.rs")),
    ("cat", include_str!("../../../td-util/src/cat.rs")),
    ("cmp", include_str!("../../../td-util/src/cmp.rs")),
    ("cpio", include_str!("../../../td-util/src/cpio.rs")),
    ("diff", include_str!("../../../td-util/src/diff.rs")),
    ("dmesg", include_str!("../../../td-util/src/dmesg.rs")),
    ("fileattr", include_str!("../../../td-util/src/fileattr.rs")),
    ("fileops", include_str!("../../../td-util/src/fileops.rs")),
    ("find", include_str!("../../../td-util/src/find.rs")),
    ("flock", include_str!("../../../td-util/src/flock.rs")),
    ("free", include_str!("../../../td-util/src/free.rs")),
    (
        "gen_init_cpio",
        include_str!("../../../td-util/src/gen_init_cpio.rs"),
    ),
    ("gz", include_str!("../../../td-util/src/gz.rs")),
    ("hwcheck", include_str!("../../../td-util/src/hwcheck.rs")),
    ("less", include_str!("../../../td-util/src/less.rs")),
    ("od", include_str!("../../../td-util/src/od.rs")),
    ("printf", include_str!("../../../td-util/src/printf.rs")),
    ("procfs", include_str!("../../../td-util/src/procfs.rs")),
    ("ps", include_str!("../../../td-util/src/ps.rs")),
    ("reset", include_str!("../../../td-util/src/reset.rs")),
    ("shasum", include_str!("../../../td-util/src/shasum.rs")),
    ("sleep", include_str!("../../../td-util/src/sleep.rs")),
    ("sys", include_str!("../../../td-util/src/sys.rs")),
    ("tar", include_str!("../../../td-util/src/tar.rs")),
    ("term", include_str!("../../../td-util/src/term.rs")),
    ("test", include_str!("../../../td-util/src/test.rs")),
    ("uname", include_str!("../../../td-util/src/uname.rs")),
    ("which", include_str!("../../../td-util/src/which.rs")),
    ("xargs", include_str!("../../../td-util/src/xargs.rs")),
];

// The files main.rs reaches by `#[path]` (td-util-model's, td-alloc's, td-inflate's and the
// engine's): its CRC, inflater, DEFLATE encoder, gzip file read and SHA-256, the ones
// source preparation trusts, the tar reader and writer, td-alloc and td-alloc-std. Staged at the
// checkout's own layout so the relative path resolves.
// Each with its staged path spelled out: builder/src/affected.rs reads this
// text for the destination of every `#[path]` include it routes here.
const ENGINE: &[(&str, &str, &str)] = &[
    (
        "devt",
        "{src}/td-init/src/devt.rs",
        include_str!("../../../td-init/src/devt.rs"),
    ),
    (
        "regex",
        "{src}/td-regex/src/regex.rs",
        include_str!("../../../td-regex/src/regex.rs"),
    ),
    (
        "model_archive",
        "{src}/td-util-model/src/model_archive.rs",
        include_str!("../../../td-util-model/src/model_archive.rs"),
    ),
    (
        "model_printf",
        "{src}/td-util-model/src/model_printf.rs",
        include_str!("../../../td-util-model/src/model_printf.rs"),
    ),
    (
        "model_bytes",
        "{src}/td-util-model/src/model_bytes.rs",
        include_str!("../../../td-util-model/src/model_bytes.rs"),
    ),
    (
        "model_predicate",
        "{src}/td-util-model/src/model_predicate.rs",
        include_str!("../../../td-util-model/src/model_predicate.rs"),
    ),
    (
        "model_glob",
        "{src}/td-util-model/src/model_glob.rs",
        include_str!("../../../td-util-model/src/model_glob.rs"),
    ),
    (
        "model_diff",
        "{src}/td-util-model/src/model_diff.rs",
        include_str!("../../../td-util-model/src/model_diff.rs"),
    ),
    (
        "stat_fields",
        "{src}/td-svc-model/src/stat_fields.rs",
        include_str!("../../../td-svc-model/src/stat_fields.rs"),
    ),
    (
        "model_process",
        "{src}/td-util-model/src/model_process.rs",
        include_str!("../../../td-util-model/src/model_process.rs"),
    ),
    (
        "model_memory",
        "{src}/td-util-model/src/model_memory.rs",
        include_str!("../../../td-util-model/src/model_memory.rs"),
    ),
    (
        "tar_extract",
        "{src}/engine/src/tar_extract.rs",
        include_str!("../../../engine/src/tar_extract.rs"),
    ),
    (
        "crc32",
        "{src}/engine/src/crc32.rs",
        include_str!("../../../engine/src/crc32.rs"),
    ),
    (
        "allocation",
        "{src}/td-alloc/src/lib.rs",
        include_str!("../../../td-alloc/src/lib.rs"),
    ),
    (
        "hash_map",
        "{src}/td-alloc-std/src/hash_map.rs",
        include_str!("../../../td-alloc-std/src/hash_map.rs"),
    ),
    (
        "deflate",
        "{src}/td-inflate/src/deflate.rs",
        include_str!("../../../td-inflate/src/deflate.rs"),
    ),
    (
        "gzip",
        "{src}/td-inflate/src/gzip.rs",
        include_str!("../../../td-inflate/src/gzip.rs"),
    ),
    (
        "tar_write",
        "{src}/engine/src/tar_write.rs",
        include_str!("../../../engine/src/tar_write.rs"),
    ),
];

// Build the same td-primitives library as Cargo, excluding test-only modules.
const PRIMITIVES: &[(&str, &str)] = &[
    (
        "accel.rs",
        include_str!("../../../td-primitives/src/accel.rs"),
    ),
    (
        "aes128_cfb.rs",
        include_str!("../../../td-primitives/src/aes128_cfb.rs"),
    ),
    (
        "aes256_ctr.rs",
        include_str!("../../../td-primitives/src/aes256_ctr.rs"),
    ),
    (
        "aes_gcm.rs",
        include_str!("../../../td-primitives/src/aes_gcm.rs"),
    ),
    (
        "aes_ni.rs",
        include_str!("../../../td-primitives/src/aes_ni.rs"),
    ),
    (
        "bcrypt_pbkdf.rs",
        include_str!("../../../td-primitives/src/bcrypt_pbkdf.rs"),
    ),
    (
        "bignum.rs",
        include_str!("../../../td-primitives/src/bignum.rs"),
    ),
    (
        "chacha20_poly1305.rs",
        include_str!("../../../td-primitives/src/chacha20_poly1305.rs"),
    ),
    (
        "chacha_avx2.rs",
        include_str!("../../../td-primitives/src/chacha_avx2.rs"),
    ),
    ("ct.rs", include_str!("../../../td-primitives/src/ct.rs")),
    (
        "curve25519.rs",
        include_str!("../../../td-primitives/src/curve25519.rs"),
    ),
    ("der.rs", include_str!("../../../td-primitives/src/der.rs")),
    ("ec.rs", include_str!("../../../td-primitives/src/ec.rs")),
    (
        "ed448.rs",
        include_str!("../../../td-primitives/src/ed448.rs"),
    ),
    (
        "hmac.rs",
        include_str!("../../../td-primitives/src/hmac.rs"),
    ),
    (
        "keccak.rs",
        include_str!("../../../td-primitives/src/keccak.rs"),
    ),
    ("lib.rs", include_str!("../../../td-primitives/src/lib.rs")),
    (
        "mldsa87.rs",
        include_str!("../../../td-primitives/src/mldsa87.rs"),
    ),
    (
        "mlkem768.rs",
        include_str!("../../../td-primitives/src/mlkem768.rs"),
    ),
    (
        "random.rs",
        include_str!("../../../td-primitives/src/random.rs"),
    ),
    ("rsa.rs", include_str!("../../../td-primitives/src/rsa.rs")),
    ("sha.rs", include_str!("../../../td-primitives/src/sha.rs")),
    (
        "sha_ni.rs",
        include_str!("../../../td-primitives/src/sha_ni.rs"),
    ),
    (
        "sntrup761.rs",
        include_str!("../../../td-primitives/src/sntrup761.rs"),
    ),
];

// Build calendar and civil as distinct rlibs, matching their Cargo boundary.
const CALENDAR: &[(&str, &str)] = &[
    ("lib.rs", include_str!("../../../td-calendar/src/lib.rs")),
    (
        "gregorian.rs",
        include_str!("../../../td-calendar/src/gregorian.rs"),
    ),
    (
        "monotonic.rs",
        include_str!("../../../td-calendar/src/monotonic.rs"),
    ),
];

const CIVIL_STD: &[(&str, &str)] = &[("lib.rs", include_str!("../../../td-civil-std/src/lib.rs"))];

const CIVIL: &[(&str, &str)] = &[
    ("lib.rs", include_str!("../../../td-civil/src/lib.rs")),
    ("tzif.rs", include_str!("../../../td-civil/src/tzif.rs")),
];

// td-inflate's deflate.rs and gzip.rs name their heap types through td-std,
// whose one file is built as an rlib beside td-civil's.
const STD: &[(&str, &str)] = &[("lib.rs", include_str!("../../../td-std/src/lib.rs"))];

// Cargo exposes these helpers through td-fs. The bootstrap recipe stages
// publication as its rlib root and adds the device number split.
const FS: &[(&str, &str)] = &[
    (
        "publication.rs",
        concat!(
            include_str!("../../../td-fs/src/publication.rs"),
            "\nmod device; pub use device::device_numbers;\n"
        ),
    ),
    ("device.rs", include_str!("../../../td-fs/src/device.rs")),
    ("entry.rs", include_str!("../../../td-fs/src/entry.rs")),
    ("replace.rs", include_str!("../../../td-fs/src/replace.rs")),
];

pub fn recipe() -> Recipe {
    build("td-util", "rust-toolchain")
}

/// td-util compiled by `rust`'s rustc into the output `name`, staged under
/// `{src}/<name>` so the ladder's tool-provider roster names its bodies.
pub fn build(name: &str, rust: &str) -> Recipe {
    let rustc = format!("{{in:{rust}}}/bin/rustc");
    let rustc = rustc.as_str();
    let main_rs = format!("{{src}}/{name}/src/main.rs");

    let mut steps = Vec::new();
    steps.push(Step::MkDir {
        path: "{out}/bin".into(),
    });
    // The checkout's layout under {src}: main.rs's `#[path]` includes reach
    // `../../engine/src`, and the ladder's tool-provider roster names these
    // bodies by where they are written.
    steps.push(Step::WriteFile {
        path: main_rs.clone(),
        content: MAIN_RS.into(),
        exec: false,
    });
    // Every module `main.rs` declares must sit beside it so `rustc src/main.rs`
    // can resolve `mod NAME;` from the filesystem.
    for (module, source) in MODULES {
        steps.push(Step::WriteFile {
            path: format!("{{src}}/{name}/src/{module}.rs"),
            content: (*source).into(),
            exec: false,
        });
    }
    for (_, path, source) in ENGINE {
        steps.push(Step::WriteFile {
            path: (*path).into(),
            content: (*source).into(),
            exec: false,
        });
    }
    for (krate, files, name, library, source) in [
        (
            "primitives",
            PRIMITIVES,
            "td_primitives",
            "{src}/libtd_primitives.rlib",
            "{src}/td-primitives/src/lib.rs",
        ),
        (
            "calendar",
            CALENDAR,
            "td_calendar",
            "{src}/libtd_calendar.rlib",
            "{src}/td-calendar/src/lib.rs",
        ),
        (
            "std",
            STD,
            "td_std",
            "{src}/libtd_std.rlib",
            "{src}/td-std/src/lib.rs",
        ),
        (
            "civil",
            CIVIL,
            "td_civil",
            "{src}/libtd_civil.rlib",
            "{src}/td-civil/src/lib.rs",
        ),
        (
            "civil-std",
            CIVIL_STD,
            "td_civil_std",
            "{src}/libtd_civil_std.rlib",
            "{src}/td-civil-std/src/lib.rs",
        ),
        (
            "fs",
            FS,
            "td_fs",
            "{src}/libtd_fs.rlib",
            "{src}/td-fs/src/publication.rs",
        ),
    ] {
        for (file, source) in files {
            steps.push(Step::WriteFile {
                path: format!("{{src}}/td-{krate}/src/{file}"),
                content: (*source).into(),
                exec: false,
            });
        }
        let extra = match name {
            "td_primitives" => "-Dunsafe_code",
            "td_civil" => "--extern=td_std={src}/libtd_std.rlib",
            "td_civil_std" => "--extern=td_civil={src}/libtd_civil.rlib",
            _ => "",
        };
        let args = [
            extra,
            "--edition",
            "2021",
            "--crate-name",
            name,
            "-L",
            "{src}",
            "--crate-type",
            "rlib",
            "--target",
            "x86_64-unknown-linux-gnu",
            "-C",
            "opt-level=s",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-C",
            "panic=abort",
            "-o",
            library,
            source,
        ];
        let [_, common @ ..] = &args;
        let args: &[&str] = if extra.is_empty() { common } else { &args };
        steps.push(target_rustc("{src}", rustc, args).env("SOURCE_DATE_EPOCH", "1"));
    }
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "-C",
                "opt-level=s",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                // Mirror the crate's [profile.release] (cargo never sees this
                // direct rustc build): abort — not unwind — on panic. The
                // shared target policy deliberately preserves symbols.
                "-C",
                "panic=abort",
                "-o",
                "{out}/bin/td-util",
                "--extern",
                "td_civil={src}/libtd_civil.rlib",
                "--extern",
                "td_civil_std={src}/libtd_civil_std.rlib",
                "-L",
                "dependency={src}",
                "--extern",
                "td_fs={src}/libtd_fs.rlib",
                "--extern",
                "td_std={src}/libtd_std.rlib",
                "--extern",
                "td_primitives={src}/libtd_primitives.rlib",
                &main_rs,
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-util".into()],
        exec: true,
    });
    // Fail closed on any interpreter/needed/rpath: a diagnostics tool with a
    // runtime closure is useless exactly when the closure is what broke.
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-util"]));

    Recipe::mesboot(name, "0.1")
        .build_root()
        .native_inputs(&[rust, "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::{CALENDAR, CIVIL, CIVIL_STD, ENGINE, FS, MAIN_RS, MODULES, PRIMITIVES, STD};

    #[test]
    fn embedded_sources_do_not_contain_recipe_template_tokens() {
        let sources = std::iter::once(("main", MAIN_RS))
            .chain(MODULES.iter().copied())
            .chain(
                CALENDAR
                    .iter()
                    .chain(CIVIL)
                    .chain(CIVIL_STD)
                    .chain(FS)
                    .chain(PRIMITIVES)
                    .chain(STD)
                    .copied(),
            )
            .chain(ENGINE.iter().map(|(name, _, source)| (*name, *source)));
        const TOKENS: &[&str] = &[
            "{root}",
            "{src}",
            "{out}",
            "{tools}",
            "{jobs}",
            "{in:",
            "{payload:",
        ];
        for (name, source) in sources {
            for &token in TOKENS {
                assert!(
                    !source.contains(token),
                    "embedded {name}.rs contains {token}: WriteFile would interpret source as a recipe template"
                );
            }
        }
    }

    /// Every `mod NAME;` in main.rs must have its source embedded here.
    ///
    /// The recipe writes `{src}/NAME.rs` per MODULES entry and rustc resolves the
    /// `mod` line against that directory, so a name declared but not embedded is a
    /// compile error inside the sandbox — surfacing only in the heavy recipe leg,
    /// long after a green `cargo test`. The reverse (an embedded module nothing
    /// declares) is dead source shipped into the build, so both directions red.
    #[test]
    fn modules_match_the_mod_lines_in_main_rs() {
        let mut declared: Vec<&str> = MAIN_RS
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("mod ").and_then(|r| r.strip_suffix(';')))
            .collect();
        declared.sort_unstable();
        // `#[cfg(test)] mod tests { ... }` is a brace form, so the `;` suffix above
        // already excludes it; assert that rather than trusting it.
        for inline in ["tests", "confinement"] {
            assert!(
                !declared.contains(&inline),
                "the inline `{inline}` module is not a file and must not be embedded"
            );
        }
        let mut embedded: Vec<&str> = MODULES
            .iter()
            .map(|(n, _)| *n)
            .chain(ENGINE.iter().map(|(n, _, _)| *n))
            .collect();
        embedded.sort_unstable();
        assert_eq!(
            declared, embedded,
            "MODULES and main.rs's `mod` lines disagree — a name in one and not the \
             other only reds when the recipe builds"
        );
        assert!(
            !declared.is_empty(),
            "parsing found no `mod` lines at all, so this test would pass vacuously"
        );
    }

    /// The crate root must DENY, not FORBID, the unsafe lint.
    ///
    /// `less` needs `ioctl(2)`, whose one scoped `#[allow]` a `forbid` cannot host:
    /// reverting this line to `forbid` does not red here, it reds inside the sandbox
    /// minutes into the heavy leg. The SIZE of that surface is held by `main.rs`'s
    /// own `mod confinement` tests; this only holds the door open.
    #[test]
    fn the_embedded_crate_root_denies_rather_than_forbids() {
        let lint = concat!("unsafe_", "code");
        assert!(
            MAIN_RS.contains(&format!("{}![deny({lint})]", "#")),
            "the embedded crate root must deny the unsafe lint"
        );
        assert!(
            !MAIN_RS.contains(&format!("{}![forbid({lint})]", "#")),
            "forbid cannot host the scoped allow sys.rs needs"
        );
    }

    /// Every embedded source IS the file that sits beside `main.rs` on disk.
    ///
    /// `MODULES` pins module NAMES against `main.rs`'s `mod` lines; it says nothing
    /// about where each `include_str!` points. That gap matters now that `sys.rs`
    /// and `term.rs` are the crate's unsafe surface: a path aimed at a file outside
    /// `td-util/src/` would ship bytes that `main.rs`'s `mod confinement` — which
    /// walks `CARGO_MANIFEST_DIR/src` — never reads, so the whole confinement would
    /// be asserting about source the build does not use, with every test green.
    #[test]
    fn every_embedded_source_is_the_file_on_disk() {
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../td-util/src");
        let read = |name: &str| std::fs::read_to_string(src.join(name)).unwrap_or_default();
        let main = read("main.rs");
        assert!(
            !main.is_empty(),
            "td-util/src/main.rs must be readable, or this is vacuous"
        );
        assert_eq!(
            MAIN_RS, main,
            "the embedded crate root is not td-util/src/main.rs"
        );
        for (name, source) in MODULES {
            let on_disk = read(&format!("{name}.rs"));
            assert!(
                !on_disk.is_empty(),
                "td-util/src/{name}.rs must be readable"
            );
            assert_eq!(
                *source, on_disk,
                "the embedded '{name}' is not td-util/src/{name}.rs; the confinement \
                 tests read the file, the build ships these bytes"
            );
        }
        let repo = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (name, files) in [
            ("td-primitives", PRIMITIVES),
            ("td-calendar", CALENDAR),
            ("td-civil", CIVIL),
            ("td-civil-std", CIVIL_STD),
            ("td-std", STD),
        ] {
            let dir = repo.join(name).join("src");
            for (file, source) in files {
                let on_disk = std::fs::read_to_string(dir.join(file)).unwrap();
                assert_eq!(*source, on_disk, "the embedded {name} {file} must match");
            }
        }
        for (file, source) in FS {
            let on_disk = std::fs::read_to_string(repo.join("td-fs/src").join(file)).unwrap();
            let source = if *file == "publication.rs" {
                source
                    .strip_suffix("\nmod device; pub use device::device_numbers;\n")
                    .unwrap()
            } else {
                source
            };
            assert_eq!(source, on_disk, "embedded td-fs {file}");
        }
        for (name, path, source) in ENGINE {
            let tree = if name.starts_with("model_") {
                "td-util-model"
            } else if *name == "hash_map" {
                "td-alloc-std"
            } else if *name == "regex" {
                "td-regex"
            } else if *name == "devt" {
                "td-init"
            } else if *name == "stat_fields" {
                "td-svc-model"
            } else if *name == "gzip" || *name == "deflate" {
                "td-inflate"
            } else {
                "engine"
            };
            let relative = if *name == "allocation" {
                "td-alloc/src/lib.rs".to_string()
            } else {
                format!("{tree}/src/{name}.rs")
            };
            assert_eq!(*path, format!("{{src}}/{relative}"));
            let on_disk = std::fs::read_to_string(repo.join(&relative)).unwrap();
            assert!(!on_disk.is_empty(), "{relative} must be readable");
            assert_eq!(*source, on_disk, "the embedded '{name}' is not {relative}");
            let attr = format!("#[path = \"../../{relative}\"]");
            assert_eq!(
                MAIN_RS.matches(&attr).count(),
                1,
                "main.rs must reach {relative} by exactly one #[path]"
            );
        }
    }
}
