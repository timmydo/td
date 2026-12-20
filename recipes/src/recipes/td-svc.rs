use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// td-svc — target-built static service supervisor.
//
// This recipe compiles the td-svc CRATE's binary source (`src/main.rs` plus its
// sibling modules) into a statically-linked target ELF. The sources are embedded
// via `include_str!` so the lintable/testable crate and the shipped binary are
// ONE source of truth and cannot drift; the path escapes the
// `recipes/src/recipes/*.rs` catalog glob, so it is not itself a recipe module.
//
// SCOPE: service supervision moved OFF PID 1 — dependency ordering, restart
// backoff, readiness probing, an ordered shutdown, Ctrl-Alt-Del, and log
// capture. `td-svc/DESIGN.md` is the normative specification.
//
// td-svc is a target-side unsafe exception (UNSAFE.md), and only just: one scoped
// `#[allow]` on a `syscall2` body carrying `kill(2)`, and nothing else. It
// `#![deny(unsafe_code)]`s, since `forbid` cannot host that allow. Everything
// else is reachable through safe `std` — `Command`/`Child` for processes,
// `CommandExt::process_group` for groups, `/proc` reads for liveness and
// membership, `UnixListener` for control, and two `/proc/sys/kernel` writes for
// Ctrl-Alt-Del. DESIGN.md §4 records the route for each, so a future edit that
// reaches for `unsafe` has to argue against a written answer rather than an
// absence.
//
// Why mesboot-style (rustc invoked directly) rather than `Recipe::rust`, and why
// static: identical to td-util/td-sh/td-kexec. A supervisor that cannot run when
// the dynamic closure is unreachable is worthless precisely when it is needed —
// it is PID 1's only child on a booted machine — so the binary is a static
// ET_EXEC with an EMPTY runtime closure, which the cargo target-Rust path cannot
// produce. `+crt-static` pulls libc.a/libm.a and `relocation-model=static`
// yields a classic ET_EXEC with no PT_INTERP.
//
// The actual static link needs the full target toolchain (no target rustc in
// the loop sandbox); the sibling td-svc-test carries that build+assert check.
//
// The crate root (`main.rs`) declares each sibling module with `mod NAME;`, so a
// single `rustc src/main.rs` pulls them all in, but only if every module file
// is present next to it in {src}/td-svc/src, and the shared manifest source
// at {src}/engine/src, where its `#[path]` reaches. Keep MODULES in sync with
// `main.rs`'s `mod` lines.
//
// Every source below is written out with a WriteFile, which the ladder
// `no_bootstrap_step_invokes_host_find_or_xargs` guard scans as a command
// surface. A `.rs` body is read only INSIDE its string literals, so an
// identifier like `Iterator::find` is free; what must not appear is a bare
// `find`/`xargs` in a LITERAL, which reads exactly as a command name would.
// That guard's roster exempts named reviewed bodies from even that, and none
// of td-svc's is on it.
const MAIN_RS: &str = include_str!("../../../td-svc/src/main.rs");

/// Where the shared manifest source is staged: where `main.rs`'s `#[path]`
/// reaches from `{src}/td-svc/src`.
const SHARED_MANIFEST: &str = "{src}/engine/src/service_bundle.rs";

// Build the same policy crate Cargo checks on the host.
const MODEL: &[(&str, &str)] = &[
    (
        "td-svc-model/src/launch",
        include_str!("../../../td-svc-model/src/launch.rs"),
    ),
    (
        "td-svc-model/src/deadlines",
        include_str!("../../../td-svc-model/src/deadlines.rs"),
    ),
    (
        "td-svc-model/src/logs",
        include_str!("../../../td-svc-model/src/logs.rs"),
    ),
    (
        "td-svc-model/src/ordering",
        include_str!("../../../td-svc-model/src/ordering.rs"),
    ),
    (
        "td-svc-model/src/values",
        include_str!("../../../td-svc-model/src/values.rs"),
    ),
    (
        "td-svc-model/src/process",
        include_str!("../../../td-svc-model/src/process.rs"),
    ),
    (
        "td-svc-model/src/pressure",
        include_str!("../../../td-svc-model/src/pressure.rs"),
    ),
    (
        "td-svc-model/src/backoff",
        include_str!("../../../td-svc-model/src/backoff.rs"),
    ),
    (
        "td-svc-model/src/lib",
        include_str!("../../../td-svc-model/src/lib.rs"),
    ),
];

// (module basename, source text). rustc resolves `mod NAME;` to `{src}/NAME.rs`.
const MODULES: &[(&str, &str)] = &[
    ("bundles", include_str!("../../../td-svc/src/bundles.rs")),
    ("button", include_str!("../../../td-svc/src/button.rs")),
    ("cad", include_str!("../../../td-svc/src/cad.rs")),
    ("cgroup", include_str!("../../../td-svc/src/cgroup.rs")),
    ("control", include_str!("../../../td-svc/src/control.rs")),
    ("evict", include_str!("../../../td-svc/src/evict.rs")),
    ("logs", include_str!("../../../td-svc/src/logs.rs")),
    ("oom", include_str!("../../../td-svc/src/oom.rs")),
    ("order", include_str!("../../../td-svc/src/order.rs")),
    ("pair", include_str!("../../../td-svc/src/pair.rs")),
    ("procfs", include_str!("../../../td-svc/src/procfs.rs")),
    (
        "service_bundle",
        include_str!("../../../engine/src/service_bundle.rs"),
    ),
    (
        "supervise",
        include_str!("../../../td-svc/src/supervise.rs"),
    ),
    ("sys", include_str!("../../../td-svc/src/sys.rs")),
    ("table", include_str!("../../../td-svc/src/table.rs")),
];

/// The module names `main.rs` actually declares. `MODULES` above must match
/// them exactly: rustc resolves each `mod NAME;` to `{src}/NAME.rs`, and the
/// recipe writes only what `MODULES` lists.
#[cfg(test)]
fn declared_modules() -> Vec<&'static str> {
    let mut names = Vec::new();
    for line in MAIN_RS.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("mod ") {
            if let Some(name) = rest.strip_suffix(';') {
                names.push(name);
            }
        }
    }
    names
}

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let mut steps = crate::shared::allocation_sources();
    for path in [
        "{out}/bin",
        "{src}/td-svc/src",
        "{src}/td-svc-model/src",
        "{src}/engine/src",
    ] {
        steps.push(Step::MkDir { path: path.into() });
    }
    steps.push(Step::WriteFile {
        path: "{src}/td-svc/src/main.rs".into(),
        content: MAIN_RS.into(),
        exec: false,
    });
    // Every module `main.rs` declares sits beside it so `rustc main.rs` can
    // resolve `mod NAME;` from the filesystem; the shared manifest source sits
    // where its `#[path]` reaches, the repository's own layout, and the model
    // where its own rustc reads it.
    for (name, source) in MODULES.iter().chain(MODEL) {
        let path = if *name == "service_bundle" {
            SHARED_MANIFEST.into()
        } else {
            let dir = if name.starts_with("td-svc-model/") {
                ""
            } else {
                "td-svc/src/"
            };
            format!("{{src}}/{dir}{name}.rs")
        };
        steps.push(Step::WriteFile {
            path,
            content: (*source).into(),
            exec: false,
        });
    }
    for args in [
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
            "-C",
            "panic=abort",
            "--crate-name",
            "td_std",
            "--crate-type",
            "rlib",
            "-o",
            "{root}/libtd_std.rlib",
            "{src}/td-std/src/lib.rs",
        ][..],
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
            "-C",
            "panic=abort",
            "--crate-name",
            "td_alloc",
            "--crate-type",
            "rlib",
            "--extern",
            "td_std={root}/libtd_std.rlib",
            "-o",
            "{root}/libtd_alloc.rlib",
            "{src}/td-alloc/src/owned.rs",
        ],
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
            "-C",
            "panic=abort",
            "--crate-name",
            "td_svc_model",
            "--crate-type",
            "rlib",
            "-o",
            "{root}/libtd_svc_model.rlib",
            "{src}/td-svc-model/src/lib.rs",
        ][..],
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
            "-C",
            "panic=abort",
            "--extern",
            "td_svc_model={root}/libtd_svc_model.rlib",
            "--extern",
            "td_alloc={root}/libtd_alloc.rlib",
            "-L",
            "dependency={root}",
            "-o",
            "{out}/bin/td-svc",
            "{src}/td-svc/src/main.rs",
        ],
    ] {
        steps.push(target_rustc("{src}", rustc, args).env("SOURCE_DATE_EPOCH", "1"));
    }
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-svc".into()],
        exec: true,
    });
    steps.push(Step::WriteFile {
        path: "{src}/pair-tests.rs".into(),
        content: include_str!("../../../td-svc/tests/pair.rs").into(),
        exec: false,
    });
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--test",
                "--crate-name",
                "pair_tests",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{root}/pair-tests",
                "{src}/pair-tests.rs",
            ],
        )
        .env("TD_SVC_TEST_BINARY", "{out}/bin/td-svc")
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::run("{root}", &["{root}/pair-tests"]));
    // Fail closed on any interpreter/needed/rpath: PID 1's only child must come
    // up before, and independently of, any dynamic closure.
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-svc"]));

    Recipe::mesboot("td-svc", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_rust_does_not_contain_live_recipe_templates() {
        for (name, source) in std::iter::once(("main", MAIN_RS))
            .chain(MODULES.iter().chain(MODEL).copied())
            .chain(std::iter::once((
                "pair-tests",
                include_str!("../../../td-svc/tests/pair.rs"),
            )))
        {
            for template in [
                "{root}",
                "{src}",
                "{out}",
                "{tools}",
                "{jobs}",
                "{in:",
                "{payload:",
            ] {
                assert!(
                    !source.contains(template),
                    "{name}.rs contains recipe template {template}"
                );
            }
        }
    }

    #[test]
    fn stages_the_complete_policy_library() {
        let root = MODEL
            .iter()
            .find(|(n, _)| *n == "td-svc-model/src/lib")
            .unwrap()
            .1;
        let mut declared = vec!["td-svc-model/src/lib".to_owned()];
        for line in root.lines() {
            if let Some(name) = line
                .trim()
                .strip_prefix("pub mod ")
                .and_then(|s| s.strip_suffix(';'))
            {
                declared.push(format!("td-svc-model/src/{name}"));
            }
        }
        assert!(declared.len() > 1);
        declared.sort_unstable();
        let mut staged: Vec<_> = MODEL.iter().map(|(name, _)| *name).collect();
        staged.sort_unstable();
        assert_eq!(staged, declared);
    }

    /// `MODULES` and `main.rs`'s `mod` lines must agree exactly.
    ///
    /// This test exists because its absence was a build-breaker: landing 3 added
    /// `mod control;` to the crate and not to `MODULES`, so the recipe wrote out
    /// five files beside a `main.rs` that declared six and `rustc` failed with
    /// `file not found for module `control``. Nothing on the per-PR tier saw it —
    /// host `cargo test` and `clippy` compile from the real `td-svc/src`, where
    /// the file exists; only the recipe build, which is daily-tier, uses this
    /// list. td-login and td-firstboot have carried this guard for exactly this
    /// case; td-svc was the one that did not.
    #[test]
    fn the_recipe_writes_out_exactly_the_modules_the_crate_declares() {
        let mut declared = declared_modules();
        let mut written: Vec<&str> = MODULES.iter().map(|(name, _)| *name).collect();
        declared.sort_unstable();
        written.sort_unstable();
        assert_eq!(
            written, declared,
            "MODULES and src/main.rs's `mod` lines disagree; rustc resolves each \
             `mod NAME;` to {{src}}/NAME.rs, so every declared module must be written \
             out and nothing else should be"
        );
        assert!(
            declared.len() >= 6,
            "only {} modules parsed out of the embedded crate root — the scan has gone \
             stale and this test is now vacuous",
            declared.len()
        );
    }

    #[test]
    fn delegated_cgroup_paths_match_the_distribution_hierarchy() {
        let cgroup = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "cgroup").then_some(*source))
            .expect("cgroup source");
        assert!(cgroup.contains(&format!(
            "const DELEGATE: &str = {:?};",
            crate::shared::TD_APPLICATION_CGROUP_ROOT
        )));
        assert!(cgroup.contains(&format!(
            "const SESSION: &str = {:?};",
            crate::shared::TD_APPLICATION_CGROUP_SESSION
        )));
        assert!(cgroup.contains(&format!(
            "const SYSTEM: &str = {:?};",
            crate::shared::TD_SERVICE_CGROUP_ROOT
        )));
        // One roster, and a subtree write built FROM it. The literal
        // "+cpu +memory +pids" this used to pin was a second copy of the same
        // three names, so the two could disagree while both tests passed.
        let roster = format!(
            "const CONTROLLERS: &[&str] = &[{}];",
            crate::shared::TD_CGROUP_CONTROLLERS
                .iter()
                .map(|c| format!("{c:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        );
        assert!(
            cgroup.contains(&roster),
            "the controller roster is not {roster}"
        );
        assert!(
            cgroup.contains("write!(request, \"+{controller} \")"),
            "the subtree write no longer derives from the roster"
        );
    }

    /// The boot oracle and td-svc-test read the refusal td-svc prints for a
    /// bundle table, and td-svc's `services-prepare` and `run --bundles` are
    /// the image's: one marker, one verb and one table path.
    #[test]
    fn the_bundle_table_names_are_td_svc_s() {
        let bundles = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "bundles").then_some(*source))
            .expect("bundles source");
        assert!(bundles.contains(&format!(
            "pub const REFUSED_MARKER: &str = {:?};",
            crate::shared::TD_SVC_BUNDLES_REFUSED_MARKER
        )));
        assert_eq!(
            td_engine::service_bundle::TABLE_PATH,
            "/var/lib/td-svc/bundles.conf"
        );
        assert_eq!(
            td_engine::service_bundle::SERVICES_PREPARE,
            "services-prepare"
        );
        assert!(MAIN_RS.contains("const PREPARE_VERB: &str = service_bundle::SERVICES_PREPARE;"));
    }
}
