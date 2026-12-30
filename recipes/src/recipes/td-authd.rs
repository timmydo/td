use crate::shared::{split_target_debug, target_rustc};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

const SOURCES: &[(&str, &str)] = &[
    (
        "src/process_signals.rs",
        include_str!("../../../td-authd/src/process_signals.rs"),
    ),
    (
        "src/notebook_mail.rs",
        include_str!("../../../td-authd/src/notebook_mail.rs"),
    ),
    (
        "src/notebook.rs",
        include_str!("../../../td-authd/src/notebook.rs"),
    ),
    (
        "src/stderr_tail.rs",
        include_str!("../../../td-authd/src/stderr_tail.rs"),
    ),
    (
        "src/notebook_token.rs",
        include_str!("../../../td-authd/src/notebook_token.rs"),
    ),
    (
        "src/suspend.rs",
        include_str!("../../../td-authd/src/suspend.rs"),
    ),
    (
        "tests/suspend.rs",
        include_str!("../../../td-authd/tests/suspend.rs"),
    ),
    (
        "src/primary_account.rs",
        include_str!("../../../td-authd/src/primary_account.rs"),
    ),
    (
        "tests/deployment.rs",
        include_str!("../../../td-authd/tests/deployment.rs"),
    ),
    (
        "src/deployment.rs",
        include_str!("../../../td-authd/src/deployment.rs"),
    ),
    (
        "src/elevation.rs",
        include_str!("../../../td-authd/src/elevation.rs"),
    ),
    (
        "tests/elevation.rs",
        include_str!("../../../td-authd/tests/elevation.rs"),
    ),
    (
        "src/rollback.rs",
        include_str!("../../../td-authd/src/rollback.rs"),
    ),
    (
        "tests/rollback.rs",
        include_str!("../../../td-authd/tests/rollback.rs"),
    ),
    (
        "src/set_hostname.rs",
        include_str!("../../../td-authd/src/set_hostname.rs"),
    ),
    (
        "tests/set_hostname.rs",
        include_str!("../../../td-authd/tests/set_hostname.rs"),
    ),
    (
        "src/backoff.rs",
        include_str!("../../../td-authd/src/backoff.rs"),
    ),
    (
        "tests/backoff.rs",
        include_str!("../../../td-authd/tests/backoff.rs"),
    ),
    (
        "src/disk_install.rs",
        include_str!("../../../td-authd/src/disk_install.rs"),
    ),
    (
        "tests/disk_install.rs",
        include_str!("../../../td-authd/tests/disk_install.rs"),
    ),
    (
        "tests/secret_intake.rs",
        include_str!("../../../td-authd/tests/secret_intake.rs"),
    ),
    (
        "tests/secret_sys.rs",
        include_str!("../../../td-authd/tests/secret_sys.rs"),
    ),
    (
        "src/secret_sys.rs",
        include_str!("../../../td-authd/src/secret_sys.rs"),
    ),
    (
        "src/secret_request.rs",
        include_str!("../../../td-authd/src/secret_request.rs"),
    ),
    (
        "src/secret_intake.rs",
        include_str!("../../../td-authd/src/secret_intake.rs"),
    ),
    (
        "src/inspection.rs",
        include_str!("../../../td-authd/src/inspection.rs"),
    ),
    (
        "tests/inspection.rs",
        include_str!("../../../td-authd/tests/inspection.rs"),
    ),
    (
        "src/session.rs",
        include_str!("../../../td-authd/src/session.rs"),
    ),
    (
        "tests/session.rs",
        include_str!("../../../td-authd/tests/session.rs"),
    ),
    (
        "src/unlock.rs",
        include_str!("../../../td-authd/src/unlock.rs"),
    ),
    (
        "tests/unlock.rs",
        include_str!("../../../td-authd/tests/unlock.rs"),
    ),
    (
        "src/login.rs",
        include_str!("../../../td-authd/src/login.rs"),
    ),
    (
        "src/login_status.rs",
        include_str!("../../../td-authd/src/login_status.rs"),
    ),
    (
        "src/handoff.rs",
        include_str!("../../../td-authd/src/handoff.rs"),
    ),
    (
        "tests/handoff.rs",
        include_str!("../../../td-authd/tests/handoff.rs"),
    ),
    (
        "src/revocation.rs",
        include_str!("../../../td-authd/src/revocation.rs"),
    ),
    (
        "tests/revocation.rs",
        include_str!("../../../td-authd/tests/revocation.rs"),
    ),
    (
        "tests/login_status.rs",
        include_str!("../../../td-authd/tests/login_status.rs"),
    ),
    (
        "tests/login.rs",
        include_str!("../../../td-authd/tests/login.rs"),
    ),
    (
        "src/storage.rs",
        include_str!("../../../td-authd/src/storage.rs"),
    ),
    (
        "tests/storage.rs",
        include_str!("../../../td-authd/tests/storage.rs"),
    ),
    (
        "src/proof.rs",
        include_str!("../../../td-authd/src/proof.rs"),
    ),
    (
        "tests/proof.rs",
        include_str!("../../../td-authd/tests/proof.rs"),
    ),
    (
        "src/consent.rs",
        include_str!("../../../td-authd/src/consent.rs"),
    ),
    (
        "src/application.rs",
        include_str!("../../../td-authd/src/application.rs"),
    ),
    (
        "src/application_cache.rs",
        include_str!("../../../td-authd/src/application_cache.rs"),
    ),
    (
        "src/software.rs",
        include_str!("../../../td-authd/src/software.rs"),
    ),
    (
        "tests/software.rs",
        include_str!("../../../td-authd/tests/software.rs"),
    ),
    (
        "src/mount_sys.rs",
        include_str!("../../../td-authd/src/mount_sys.rs"),
    ),
    (
        "src/grant_views.rs",
        include_str!("../../../td-authd/src/grant_views.rs"),
    ),
    (
        "tests/grant_views.rs",
        include_str!("../../../td-authd/tests/grant_views.rs"),
    ),
    (
        "src/workspace.rs",
        include_str!("../../../td-authd/src/workspace.rs"),
    ),
    (
        "tests/workspace.rs",
        include_str!("../../../td-authd/tests/workspace.rs"),
    ),
    (
        "src/grant_requests.rs",
        include_str!("../../../td-authd/src/grant_requests.rs"),
    ),
    (
        "src/portal_files.rs",
        include_str!("../../../td-authd/src/portal_files.rs"),
    ),
    (
        "tests/portal_files.rs",
        include_str!("../../../td-authd/tests/portal_files.rs"),
    ),
    ("Cargo.toml", include_str!("../../../td-authd/Cargo.toml")),
    (
        "src/launch.rs",
        include_str!("../../../td-authd/src/launch.rs"),
    ),
    (
        "tests/launch.rs",
        include_str!("../../../td-authd/tests/launch.rs"),
    ),
    ("src/main.rs", include_str!("../../../td-authd/src/main.rs")),
    (
        "src/channel.rs",
        include_str!("../../../td-authd/src/channel.rs"),
    ),
    ("src/sys.rs", include_str!("../../../td-authd/src/sys.rs")),
    (
        "tests/channel.rs",
        include_str!("../../../td-authd/tests/channel.rs"),
    ),
    (
        "tests/sys.rs",
        include_str!("../../../td-authd/tests/sys.rs"),
    ),
    (
        "tests/confinement.rs",
        include_str!("../../../td-authd/tests/confinement.rs"),
    ),
];

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let [directory, facade, compile_facade] = crate::shared::direct_td_std(rustc);
    let mut steps = vec![
        directory,
        facade,
        compile_facade,
        Step::MkDir {
            path: "{src}/td-time/src".into(),
        },
        Step::WriteFile {
            path: "{src}/td-time/src/request.rs".into(),
            content: include_str!("../../../td-time/src/request.rs").into(),
            exec: false,
        },
        Step::MkDir {
            path: "{src}/td-disks/src".into(),
        },
        Step::WriteFile {
            path: "{src}/td-disks/src/setting.rs".into(),
            content: include_str!("../../../td-disks/src/setting.rs").into(),
            exec: false,
        },
    ];
    steps.push(Step::MkDir {
        path: "{out}/bin".into(),
    });
    steps.push(Step::MkDir {
        path: "{src}/td-fs/src".into(),
    });
    steps.push(Step::WriteFile {
        path: "{src}/td-fs/src/temp_dir.rs".into(),
        content: include_str!("../../../td-fs/src/temp_dir.rs").into(),
        exec: false,
    });
    for directory in ["{src}/td-authd/src", "{src}/td-authd/tests"] {
        steps.push(Step::MkDir {
            path: directory.into(),
        });
    }
    for (name, source) in SOURCES {
        steps.push(Step::WriteFile {
            path: format!("{{src}}/td-authd/{name}"),
            content: (*source).into(),
            exec: false,
        });
    }
    for directory in [
        "{src}/td-svc-model/src",
        "{src}/td-mux-core/src",
        "{src}/td-term/src",
        "{src}/td-firstboot/src",
        "{src}/engine/src",
        "{src}/td-install-consent/src",
        "{src}/td-secret/src",
        "{src}/td-calendar/src",
        "{src}/td-busd/src",
        "{src}/td-alloc/src",
        "{src}/td-alloc-std/src",
    ] {
        steps.push(Step::MkDir {
            path: directory.into(),
        });
    }
    for (path, source) in [
        (
            "{src}/td-term/src/entry_names.rs",
            include_str!("../../../td-term/src/entry_names.rs"),
        ),
        (
            "{src}/td-mux-core/src/link.rs",
            include_str!("../../../td-mux-core/src/link.rs"),
        ),
        // The links link.rs's own tests run through.
        (
            "{src}/td-mux-core/src/link_table.rs",
            include_str!("../../../td-mux-core/src/link_table.rs"),
        ),
        (
            "{src}/td-svc-model/src/stat_fields.rs",
            include_str!("../../../td-svc-model/src/stat_fields.rs"),
        ),
        (
            "{src}/td-fs/src/held_lock.rs",
            include_str!("../../../td-fs/src/held_lock.rs"),
        ),
        (
            "{src}/td-alloc-std/src/hash_map.rs",
            include_str!("../../../td-alloc-std/src/hash_map.rs"),
        ),
        // The login-reader source-closure test follows the facade's test imports.
        (
            "{src}/td-std/Cargo.toml",
            include_str!("../../../td-std/Cargo.toml"),
        ),
        // td-alloc's fallible growth, mounted by path.
        (
            "{src}/td-alloc/src/lib.rs",
            include_str!("../../../td-alloc/src/lib.rs"),
        ),
        // Application declarations joined with the workload account
        // ledger, the one source of an application's uid.
        (
            "{src}/td-busd/src/app_policy.rs",
            include_str!("../../../td-busd/src/app_policy.rs"),
        ),
        (
            "{src}/engine/src/workload_accounts.rs",
            include_str!("../../../engine/src/workload_accounts.rs"),
        ),
        (
            "{src}/engine/src/sandbox_layout.rs",
            include_str!("../../../engine/src/sandbox_layout.rs"),
        ),
        // The grant table the launch publishes from and the manifest it
        // writes for td-jail.
        (
            "{src}/engine/src/workload_grants.rs",
            include_str!("../../../engine/src/workload_grants.rs"),
        ),
        // The mountinfo derivation td-jail admits the views by.
        (
            "{src}/engine/src/mount_identity.rs",
            include_str!("../../../engine/src/mount_identity.rs"),
        ),
        (
            "{src}/td-firstboot/src/principals.rs",
            include_str!("../../../td-firstboot/src/principals.rs"),
        ),
        (
            "{src}/td-firstboot/src/principals_tests.rs",
            include_str!("../../../td-firstboot/src/principals_tests.rs"),
        ),
        // The hostname rules, which serve request 1a and consent's hostname
        // descriptions (td-secret and td-compositor include them too), and
        // request 1a's login-state predicate.
        (
            "{src}/td-firstboot/src/hostname.rs",
            include_str!("../../../td-firstboot/src/hostname.rs"),
        ),
        // The saved hostname's bounded read and synced write, which
        // set-hostname and the backoff file share with td-firstboot.
        (
            "{src}/td-firstboot/src/saved.rs",
            include_str!("../../../td-firstboot/src/saved.rs"),
        ),
        // The cutover record's bytes and the publication firstboot's
        // renders share with the revocation's record write.
        (
            "{src}/td-firstboot/src/cutover.rs",
            include_str!("../../../td-firstboot/src/cutover.rs"),
        ),
        (
            "{src}/td-secret/src/notebook_wire.rs",
            include_str!("../../../td-secret/src/notebook_wire.rs"),
        ),
        (
            "{src}/td-secret/src/login_state.rs",
            include_str!("../../../td-secret/src/login_state.rs"),
        ),
        // The admission record's bytes, shared with td-boot's selector and
        // its `admit` verb.
        (
            "{src}/td-boot/src/admission.rs",
            include_str!("../../../td-boot/src/admission.rs"),
        ),
        // Request 19's tier marker and request 1d's selector reader.
        (
            "{src}/td-secret/src/login_tier.rs",
            include_str!("../../../td-secret/src/login_tier.rs"),
        ),
        // The memory rules a credential holder requires.
        (
            "{src}/td-secret/src/memory.rs",
            include_str!("../../../td-secret/src/memory.rs"),
        ),
        (
            "{src}/engine/src/sha256.rs",
            include_str!("../../../engine/src/sha256.rs"),
        ),
        // The shared tier reader's production-appender regression.
        (
            "{src}/engine/src/boot_info.rs",
            include_str!("../../../engine/src/boot_info.rs"),
        ),
        (
            "{src}/engine/src/cpio.rs",
            include_str!("../../../engine/src/cpio.rs"),
        ),
        (
            "{src}/td-calendar/src/gregorian.rs",
            include_str!("../../../td-calendar/src/gregorian.rs"),
        ),
        (
            "{src}/engine/src/principals.rs",
            include_str!("../../../engine/src/principals.rs"),
        ),
        // The application cache's status record, td-app's.
        (
            "{src}/engine/src/flathub_app.rs",
            include_str!("../../../engine/src/flathub_app.rs"),
        ),
        // The consent channel's codec, shared with the service it supervises.
        (
            "{src}/td-install-consent/src/installation_consent.rs",
            include_str!("../../../td-install-consent/src/installation_consent.rs"),
        ),
    ] {
        steps.push(Step::WriteFile {
            path: path.into(),
            content: source.into(),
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
                "{out}/bin/td-authd",
                "{src}/td-authd/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-authd".into()],
        exec: true,
    });
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--extern",
                "td_std={root}/libtd_std.rlib",
                "--test",
                "--crate-name",
                "td_authd_tests",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{root}/channel-tests",
                "{src}/td-authd/src/main.rs",
            ],
        )
        .env("CARGO_MANIFEST_DIR", "{src}/td-authd")
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::run("{root}", &["{root}/channel-tests"]));
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-authd"]));

    Recipe::mesboot("td-authd", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            r#"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-authd 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_sources_match_the_complete_crate_and_have_no_live_templates() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../td-authd");
        let mut actual = vec!["Cargo.toml".to_string()];
        for directory in ["src", "tests"] {
            for entry in std::fs::read_dir(root.join(directory)).unwrap() {
                let entry = entry.unwrap();
                assert!(entry.file_type().unwrap().is_file());
                let name = format!("{directory}/{}", entry.file_name().to_str().unwrap());
                // This standalone td-vmm driver is host-only diagnostic code.
                if !matches!(
                    name.as_str(),
                    "tests/launch_vm.rs" | "tests/launch_taskmgr_vm.rs" | "tests/launch_web_vm.rs"
                ) {
                    actual.push(name);
                }
            }
        }
        let mut embedded: Vec<String> = SOURCES
            .iter()
            .map(|(name, _)| (*name).to_string())
            .collect();
        actual.sort();
        embedded.sort();
        assert_eq!(actual, embedded);
        for (name, source) in SOURCES {
            assert_eq!(std::fs::read_to_string(root.join(name)).unwrap(), *source);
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
                    "{name}: live template {template}"
                );
            }
        }
    }

    /// td-authd reads at most `LOGIN_RESULT` bytes of `td-secret
    /// inspect-login`'s answer: `1a 01`, the version, the count and the
    /// record's most fingerprints. Neither crate compiles against the other,
    /// and the sandboxed td-authd build stages neither td-secret source, so
    /// the bound is tied here, on the host.
    #[test]
    fn the_login_bound_is_td_secrets_longest_inspection() {
        const INSPECTION: &str = include_str!("../../../td-authd/src/inspection.rs");
        const STORE: &str = include_str!("../../../td-secret/src/login_store.rs");
        const RECORD: &str = include_str!("../../../td-secret/src/login_record.rs");
        for (source, line) in [
            (INSPECTION, "const LOGIN_RESULT: usize = 36;"),
            (
                STORE,
                "pub(super) const MAX_INSPECTION: usize = 4 + 4 * MAX_SLOTS;",
            ),
            (RECORD, "pub(super) const MAX_SLOTS: usize = 8;"),
        ] {
            assert_eq!(source.matches(line).count(), 1, "{line}");
        }
        assert_eq!(36, 4 + 4 * 8);
    }
}
