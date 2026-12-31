use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

const MAIN_RS: &str = include_str!("../../../td-busd/src/main.rs");
const MODULES: &[(&str, &str)] = &[
    (
        "app_policy",
        include_str!("../../../td-busd/src/app_policy.rs"),
    ),
    ("auth", include_str!("../../../td-busd/src/auth.rs")),
    (
        "authscript",
        include_str!("../../../td-busd/src/authscript.rs"),
    ),
    (
        "bus_client",
        include_str!("../../../td-busd/src/bus_client.rs"),
    ),
    ("corpus", include_str!("../../../td-busd/src/corpus.rs")),
    (
        "stat_fields",
        include_str!("../../../td-svc-model/src/stat_fields.rs"),
    ),
    ("lineage", include_str!("../../../td-busd/src/lineage.rs")),
    (
        "match_rule",
        include_str!("../../../td-busd/src/match_rule.rs"),
    ),
    ("message", include_str!("../../../td-busd/src/message.rs")),
    ("name", include_str!("../../../td-busd/src/name.rs")),
    ("policy", include_str!("../../../td-busd/src/policy.rs")),
    ("recorded", include_str!("../../../td-busd/src/recorded.rs")),
    ("registry", include_str!("../../../td-busd/src/registry.rs")),
    ("session", include_str!("../../../td-busd/src/session.rs")),
    ("sys", include_str!("../../../td-busd/src/sys.rs")),
    ("tabs", include_str!("../../../td-busd/src/tabs.rs")),
    // Compiled only by the checkout's tests; staged so every declared
    // module has its source.
    ("test_temp", include_str!("../../../td-fs/src/temp_dir.rs")),
    (
        "transport",
        include_str!("../../../td-busd/src/transport.rs"),
    ),
    ("wire", include_str!("../../../td-busd/src/wire.rs")),
    (
        "workload_accounts",
        include_str!("../../../engine/src/workload_accounts.rs"),
    ),
];

#[cfg(test)]
fn declared_modules() -> Vec<&'static str> {
    let mut modules = Vec::new();
    for line in MAIN_RS.lines() {
        if let Some(module) = line
            .trim()
            .strip_prefix("mod ")
            .and_then(|rest| rest.strip_suffix(';'))
        {
            modules.push(module);
        }
    }
    modules
}

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let mut steps = crate::shared::allocation_sources();
    steps.extend([
        Step::WriteFile {
            path: "{src}/org.tdlinux.tabs.json".into(),
            content: include_str!("../../../td-busd/src/org.tdlinux.tabs.json").into(),
            exec: false,
        },
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::WriteFile {
            path: "{src}/main.rs".into(),
            content: MAIN_RS.into(),
            exec: false,
        },
    ]);
    for (name, source) in MODULES {
        steps.push(Step::WriteFile {
            path: format!("{{src}}/{name}.rs"),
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
            "--crate-type",
            "rlib",
            "--crate-name",
            "td_std",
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
            "--crate-type",
            "rlib",
            "--crate-name",
            "td_alloc",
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
            "--extern",
            "td_alloc={root}/libtd_alloc.rlib",
            "-L",
            "dependency={root}",
            "--cfg",
            "feature=\"target-recipe\"",
            "-o",
            "{out}/bin/td-busd",
            "{src}/main.rs",
        ],
    ] {
        steps.push(target_rustc("{src}", rustc, args).env("SOURCE_DATE_EPOCH", "1"));
    }
    steps.extend([
        Step::Require {
            paths: vec!["{out}/bin/td-busd".into()],
            exec: true,
        },
        split_target_debug("{out}"),
        Step::assert_static(&["{out}/bin/td-busd"]),
    ]);

    Recipe::mesboot("td-busd", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recipe_stages_every_declared_module() {
        let mut declared = declared_modules();
        let mut staged: Vec<&str> = MODULES.iter().map(|(name, _)| *name).collect();
        declared.sort_unstable();
        staged.sort_unstable();
        assert_eq!(declared, staged);
    }

    /// UNSAFE.md, td-busd, checked against the SHIPPED source — not the crate a
    /// host cargo happens to lint. The crate has its own confinement tests;
    /// this is the one that binds the roster to the bytes the recipe writes
    /// into the store, which is what the roster is a claim about.
    ///
    /// Its predecessor asserted the crate carried NO surface, and taking one
    /// redded it. That was the design: the amendment had to be a landing
    /// rather than a diff nobody noticed, and it was.
    #[test]
    fn the_shipped_source_confines_the_unsafe_lint_to_its_surface() {
        let keyword = format!("un{}", "safe");
        let lint = format!("{keyword}_code");
        assert!(MAIN_RS.contains(&format!("#![deny({lint})]")));
        assert!(!MAIN_RS.contains(&format!("#![forbid({lint})]")));
        for (module, text) in std::iter::once(&("main", MAIN_RS)).chain(MODULES.iter()) {
            let bare = text
                .matches(&keyword)
                .count()
                .saturating_sub(text.matches(&lint).count());
            if *module == "sys" {
                continue;
            }
            assert_eq!(bare, 0, "{module} names the {keyword} keyword");
        }
    }

    /// The roster itself, by number, against the shipped bytes: two scoped
    /// allows and three syscalls. `close(2)` is deliberately off it, because
    /// the `OwnedFd` adoption means `std` performs every close.
    #[test]
    fn the_shipped_syscall_layer_is_the_rostered_surface() {
        let lint = format!("un{}_code", "safe");
        let sys = MODULES
            .iter()
            .find(|(name, _)| *name == "sys")
            .map(|(_, text)| *text)
            .unwrap_or_default();
        assert_eq!(sys.matches(&format!("#[allow({lint})]")).count(), 2);
        assert_eq!(sys.matches("const SYS_").count(), 3);
        for (name, number) in [
            ("SYS_SENDMSG", "46"),
            ("SYS_RECVMSG", "47"),
            ("SYS_GETSOCKOPT", "55"),
        ] {
            assert!(
                sys.contains(&format!("const {name}: usize = {number};")),
                "{name} is not pinned to {number}"
            );
        }
        assert!(!sys.contains("SYS_CLOSE"));
        assert_eq!(sys.matches("OwnedFd::from_raw_fd").count(), 1);
    }

    #[test]
    fn recipe_embeds_the_linted_crate_source() {
        let steps = recipe().steps.expect("td-busd steps");
        assert!(steps.iter().any(|step| {
            matches!(
                step,
                Step::WriteFile { path, content, .. }
                    if path == "{src}/main.rs" && content == MAIN_RS
            )
        }));
        for (name, source) in MODULES {
            let staged = format!("{{src}}/{name}.rs");
            assert!(
                steps.iter().any(|step| {
                    matches!(
                        step,
                        Step::WriteFile { path, content, .. }
                            if *path == staged && content == *source
                    )
                }),
                "{name} is not staged"
            );
        }
    }
}
