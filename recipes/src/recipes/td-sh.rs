use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// td-sh — target-built static POSIX /bin/sh (busybox-`sh` replacement).
//
// This recipe compiles the td-sh CRATE's binary source (`src/main.rs` plus its
// sibling modules) into a statically-linked target ELF. The sources are embedded
// via `include_str!` so the lintable/testable crate and the shipped binary are
// ONE source of truth and cannot drift; the path escapes the
// `recipes/src/recipes/*.rs` catalog glob, so it is not itself a recipe module.
//
// STATUS: the interpreter passes the seed Oils conformance corpus (resolved to
// the dash/ash goldens; see td-sh/tests/conformance.rs) — a lexer/parser, word
// expansion (parameter/command/arithmetic substitution, field splitting,
// pathname expansion), control flow, functions and the core builtins. The crate
// root confines its kernel interface to sys.rs (UNSAFE.md, td-sh).
// td-sh IS the shipped `/bin/sh` and `/bin/ash`: system-x86-64 packs this output
// into the real root and into BOTH initramfs images, where it replaced the
// busybox multicall outright rather than beside it. Every generated script --
// both `/init`s and every `/etc` script -- is interpreted by this binary.
//
// Why mesboot-style (rustc invoked directly) rather than `Recipe::rust`, and why
// static: identical to td-kexec. The busybox `sh` it replaces is boot-critical and
// runs in stage-1 init BEFORE the dynamic glibc closure is reachable, so
// the replacement must be a static ET_EXEC with an EMPTY runtime closure (no
// PT_INTERP, no DT_NEEDED) — which the cargo target-Rust path cannot produce (it
// only knows the dynamic /td/store link). `+crt-static` pulls libc.a/libm.a and
// `relocation-model=static` yields a classic ET_EXEC with no PT_INTERP. The linker
// is td-link.
//
// The actual static link needs the full target toolchain (no target rustc in
// the loop sandbox); the sibling td-sh-test carries that build+assert check.
//
// Stage ordinary modules beside main.rs and preserve the relative paths
// of the shared modules that it mounts.
//
// Every source below is written out with a WriteFile, which the ladder
// `no_bootstrap_step_invokes_host_find_or_xargs` guard scans as a command surface.
// A `.rs` body is read only INSIDE its string literals, so `Iterator::find` as an
// identifier is free; what must not appear is a bare `find`/`xargs` in a LITERAL,
// which reads exactly as a command name would. That guard's roster exempts named
// reviewed bodies from even that, and none of td-sh's is on it — td-sh names
// `Command`, which is the thing that roster's tripwire test watches for.
const MAIN_RS: &str = include_str!("../../../td-sh/src/main.rs");

// Module basename and source text.
const MODULES: &[(&str, &str)] = &[
    (
        "hash_map",
        include_str!("../../../td-alloc-std/src/hash_map.rs"),
    ),
    ("allocation", include_str!("../../../td-alloc/src/lib.rs")),
    ("fd_exec", include_str!("../../../td-sh/src/fd_exec.rs")),
    ("arith", include_str!("../../../td-sh/src/arith.rs")),
    (
        "arithmetic",
        include_str!("../../../td-sh-syntax/src/arithmetic.rs"),
    ),
    (
        "model_printf",
        include_str!("../../../td-util-model/src/model_printf.rs"),
    ),
    ("ast", include_str!("../../../td-sh-syntax/src/ast.rs")),
    ("builtin", include_str!("../../../td-sh/src/builtin.rs")),
    ("complete", include_str!("../../../td-sh/src/complete.rs")),
    (
        "completion",
        include_str!("../../../td-sh-syntax/src/completion.rs"),
    ),
    ("context", include_str!("../../../td-pty/src/context.rs")),
    ("exec", include_str!("../../../td-sh/src/exec.rs")),
    ("expand", include_str!("../../../td-sh/src/expand.rs")),
    (
        "slices",
        include_str!("../../../td-sh-syntax/src/slices.rs"),
    ),
    (
        "pathname",
        include_str!("../../../td-sh-syntax/src/pathname.rs"),
    ),
    (
        "fields",
        include_str!("../../../td-sh-syntax/src/fields.rs"),
    ),
    ("funcs", include_str!("../../../td-sh/src/funcs.rs")),
    ("group", include_str!("../../../td-sh/src/group.rs")),
    ("interrupt", include_str!("../../../td-sh/src/interrupt.rs")),
    ("jobs", include_str!("../../../td-sh/src/jobs.rs")),
    ("lexer", include_str!("../../../td-sh-syntax/src/lexer.rs")),
    ("limits", include_str!("../../../td-sh/src/limits.rs")),
    ("line", include_str!("../../../td-sh/src/line.rs")),
    (
        "line_draw",
        include_str!("../../../td-sh-syntax/src/line_draw.rs"),
    ),
    (
        "line_edit",
        include_str!("../../../td-sh-syntax/src/line_edit.rs"),
    ),
    (
        "parser",
        include_str!("../../../td-sh-syntax/src/parser.rs"),
    ),
    (
        "pattern",
        include_str!("../../../td-sh-syntax/src/pattern.rs"),
    ),
    ("process", include_str!("../../../td-sh/src/process.rs")),
    (
        "random",
        include_str!("../../../td-sh-syntax/src/random.rs"),
    ),
    ("regex", include_str!("../../../td-sh-syntax/src/regex.rs")),
    ("sys", include_str!("../../../td-sh/src/sys.rs")),
    ("term", include_str!("../../../td-sh/src/term.rs")),
    ("title", include_str!("../../../td-pty/src/title.rs")),
];

fn module_path(name: &str) -> String {
    match name {
        "allocation" => "{src}/td-alloc/src/lib.rs".into(),
        "hash_map" => "{src}/td-alloc-std/src/hash_map.rs".into(),
        "model_printf" => "{src}/td-util-model/src/model_printf.rs".into(),
        "arithmetic" => "{src}/td-sh-syntax/src/arithmetic.rs".into(),
        "line_draw" => "{src}/td-sh-syntax/src/line_draw.rs".into(),
        "line_edit" => "{src}/td-sh-syntax/src/line_edit.rs".into(),
        "completion" => "{src}/td-sh-syntax/src/completion.rs".into(),
        "context" => "{src}/td-pty/src/context.rs".into(),
        "title" => "{src}/td-pty/src/title.rs".into(),
        "fields" => "{src}/td-sh-syntax/src/fields.rs".into(),
        "pathname" => "{src}/td-sh-syntax/src/pathname.rs".into(),
        "slices" => "{src}/td-sh-syntax/src/slices.rs".into(),
        "random" => "{src}/td-sh-syntax/src/random.rs".into(),
        "ast" => "{src}/td-sh-syntax/src/ast.rs".into(),
        "lexer" => "{src}/td-sh-syntax/src/lexer.rs".into(),
        "parser" => "{src}/td-sh-syntax/src/parser.rs".into(),
        "pattern" => "{src}/td-sh-syntax/src/pattern.rs".into(),
        "regex" => "{src}/td-sh-syntax/src/regex.rs".into(),
        _ => format!("{{src}}/td-sh/src/{name}.rs"),
    }
}

#[cfg(test)]
mod tests {
    use super::{module_path, MAIN_RS, MODULES};

    #[test]
    fn shared_modules_are_staged_at_their_declared_paths() {
        for (name, _) in MODULES {
            let path = module_path(name);
            let path = path.strip_prefix("{src}/").unwrap();
            let declaration = format!("mod {name};");
            let declaration = if path.starts_with("td-sh/src/") {
                declaration
            } else {
                format!("#[path = \"../../{path}\"]\n{declaration}")
            };
            assert!(MAIN_RS.contains(&declaration), "{declaration}");
        }
    }

    /// A module `main.rs` declares but MODULES omits is never written into
    /// {src}, so `rustc src/main.rs` fails with E0583 -- inside the sandbox,
    /// twenty minutes into a recipe check. The two lists are one fact written
    /// twice. td-init and td-util already assert this; td-sh did not.
    #[test]
    fn modules_match_the_mod_lines_in_main_rs() {
        let mut declared: Vec<&str> = MAIN_RS
            .lines()
            .map(str::trim)
            .filter_map(|l| l.strip_prefix("mod ").and_then(|r| r.strip_suffix(';')))
            .collect();
        declared.sort_unstable();
        // An inline `mod tests { ... }` is a brace form, so the `;` suffix above
        // already excludes it; assert that rather than trusting it.
        assert!(
            !declared.contains(&"tests"),
            "`mod tests` is inline, not a file, and must not be embedded"
        );
        let mut embedded: Vec<&str> = MODULES.iter().map(|(n, _)| *n).collect();
        embedded.sort_unstable();
        assert_eq!(
            declared, embedded,
            "MODULES and main.rs's `mod` lines disagree -- a name in one and not \
             the other is an E0583 only the recipe check would catch"
        );
        assert!(!declared.is_empty(), "no `mod` lines parsed out of main.rs");
    }
}

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let mut steps = Vec::new();
    steps.extend(crate::shared::direct_td_std(rustc).into_iter().chain([
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::WriteFile {
            path: "{src}/td-sh/src/main.rs".into(),
            content: MAIN_RS.into(),
            exec: false,
        },
    ]));
    for (name, source) in MODULES {
        steps.push(Step::WriteFile {
            path: module_path(name),
            content: (*source).into(),
            exec: false,
        });
    }
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--extern",
                "td_std={root}/libtd_std.rlib",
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
                "{out}/bin/td-sh",
                "{src}/td-sh/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-sh".into()],
        exec: true,
    });
    // Fail closed on any interpreter/needed/rpath: the shipped shell must be a
    // self-contained static ELF with an empty runtime closure (boot-critical sh).
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-sh"]));

    Recipe::mesboot("td-sh", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}
