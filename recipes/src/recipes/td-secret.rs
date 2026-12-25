use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};
const LIB_RS: &str = include_str!("../../../td-secret/src/lib.rs");
const MAIN_RS: &str = include_str!("../../../td-secret/src/main.rs");
/// The TPM 2.0 client crate td-secret depends on (td-tpm/DESIGN.md), its
/// test-only emulator oracle included: lib.rs names it by `#[path]`,
/// though `--cfg td_tpm_no_vtpm` leaves it uncompiled here.
const TPM_SOURCES: &[(&str, &str)] = &[
    (
        "{src}/td-tpm/src/tests/emulator.rs",
        include_str!("../../../td-tpm/src/tests/emulator.rs"),
    ),
    (
        "{src}/td-tpm/src/lib.rs",
        include_str!("../../../td-tpm/src/lib.rs"),
    ),
    (
        "{src}/td-tpm/src/auth.rs",
        include_str!("../../../td-tpm/src/auth.rs"),
    ),
    (
        "{src}/td-tpm/src/device_pin.rs",
        include_str!("../../../td-tpm/src/device_pin.rs"),
    ),
    (
        "{src}/td-tpm/src/lockout.rs",
        include_str!("../../../td-tpm/src/lockout.rs"),
    ),
    (
        "{src}/td-tpm/src/session.rs",
        include_str!("../../../td-tpm/src/session.rs"),
    ),
];
/// The FIDO2 client crate td-secret and td-tpm depend on
/// (td-fido/DESIGN.md): its files, with the test-only authenticator side
/// td-secret's tests compile by path.
const FIDO_SOURCES: &[(&str, &str)] = &[
    (
        "{src}/td-fido/src/lib.rs",
        include_str!("../../../td-fido/src/lib.rs"),
    ),
    (
        "{src}/td-fido/src/crypto.rs",
        include_str!("../../../td-fido/src/crypto.rs"),
    ),
    (
        "{src}/td-fido/src/hmac.rs",
        include_str!("../../../td-fido/src/hmac.rs"),
    ),
    (
        "{src}/td-fido/src/root.rs",
        include_str!("../../../td-fido/src/root.rs"),
    ),
    (
        "{src}/td-fido/src/fido_aes.rs",
        include_str!("../../../td-fido/src/fido_aes.rs"),
    ),
    (
        "{src}/td-fido/src/fido_cbor.rs",
        include_str!("../../../td-fido/src/fido_cbor.rs"),
    ),
    (
        "{src}/td-fido/src/fido_ctap.rs",
        include_str!("../../../td-fido/src/fido_ctap.rs"),
    ),
    (
        "{src}/td-fido/src/fido_device.rs",
        include_str!("../../../td-fido/src/fido_device.rs"),
    ),
    (
        "{src}/td-fido/src/hid_descriptor.rs",
        include_str!("../../../td-fido/src/hid_descriptor.rs"),
    ),
    (
        "{src}/td-fs/src/device.rs",
        include_str!("../../../td-fs/src/device.rs"),
    ),
    (
        "{src}/td-fido/src/fido_disk.rs",
        include_str!("../../../td-fido/src/fido_disk.rs"),
    ),
    (
        "{src}/td-fido/src/fido_enroll.rs",
        include_str!("../../../td-fido/src/fido_enroll.rs"),
    ),
    (
        "{src}/td-fido/src/fido_fixtures.rs",
        include_str!("../../../td-fido/src/fido_fixtures.rs"),
    ),
    (
        "{src}/td-fido/src/fido_hid.rs",
        include_str!("../../../td-fido/src/fido_hid.rs"),
    ),
    (
        "{src}/td-fido/src/fido_p256.rs",
        include_str!("../../../td-fido/src/fido_p256.rs"),
    ),
    (
        "{src}/td-fido/src/fido_pin.rs",
        include_str!("../../../td-fido/src/fido_pin.rs"),
    ),
    (
        "{src}/td-fido/src/fido_transaction.rs",
        include_str!("../../../td-fido/src/fido_transaction.rs"),
    ),
    (
        "{src}/td-fido/src/fido_virtual.rs",
        include_str!("../../../td-fido/src/fido_virtual.rs"),
    ),
    (
        "{src}/td-fido/src/fido_virtual_tests.rs",
        include_str!("../../../td-fido/src/fido_virtual_tests.rs"),
    ),
];
/// td-tpm's and td-fido's own tests' vectors.
const TEST_VECTORS: &[(&str, &str)] = &[
    (
        "{src}/td-tpm/tests/session_vectors.txt",
        include_str!("../../../td-tpm/tests/session_vectors.txt"),
    ),
    (
        "{src}/td-tpm/tests/published_vectors.txt",
        include_str!("../../../td-tpm/tests/published_vectors.txt"),
    ),
    (
        "{src}/td-fido/tests/aes_vectors.txt",
        include_str!("../../../td-fido/tests/aes_vectors.txt"),
    ),
    (
        "{src}/td-fido/tests/disk_vectors.txt",
        include_str!("../../../td-fido/tests/disk_vectors.txt"),
    ),
    (
        "{src}/td-fido/tests/login_ctap_vectors.txt",
        include_str!("../../../td-fido/tests/login_ctap_vectors.txt"),
    ),
    (
        "{src}/td-fido/tests/p256_vectors.txt",
        include_str!("../../../td-fido/tests/p256_vectors.txt"),
    ),
    (
        "{src}/td-fido/tests/pin_vectors.txt",
        include_str!("../../../td-fido/tests/pin_vectors.txt"),
    ),
];
const MODULES: &[(&str, &str)] = &[
    (
        "set_client",
        include_str!("../../../td-secret/src/set_client.rs"),
    ),
    (
        "secret_sys",
        include_str!("../../../td-authd/src/secret_sys.rs"),
    ),
    (
        "secret_request",
        include_str!("../../../td-authd/src/secret_request.rs"),
    ),
    (
        "write_operation",
        include_str!("../../../td-secret/src/write_operation.rs"),
    ),
    (
        "operation",
        include_str!("../../../td-secret/src/operation.rs"),
    ),
    ("frames", include_str!("../../../td-secret/src/frames.rs")),
    (
        "enrollment_operation",
        include_str!("../../../td-secret/src/enrollment_operation.rs"),
    ),
    ("consent", include_str!("../../../td-authd/src/consent.rs")),
    ("client", include_str!("../../../td-secret/src/client.rs")),
    ("crypto", include_str!("../../../td-secret/src/crypto.rs")),
    (
        "portable",
        include_str!("../../../td-secret/src/portable.rs"),
    ),
    (
        "fido_device",
        include_str!("../../../td-secret/src/fido_device.rs"),
    ),
    (
        "fido_metadata",
        include_str!("../../../td-secret/src/fido_metadata.rs"),
    ),
    (
        "login_operation",
        include_str!("../../../td-secret/src/login_operation.rs"),
    ),
    (
        "login_record",
        include_str!("../../../td-secret/src/login_record.rs"),
    ),
    (
        "login_state",
        include_str!("../../../td-secret/src/login_state.rs"),
    ),
    (
        "login_store",
        include_str!("../../../td-secret/src/login_store.rs"),
    ),
    (
        "login_tier",
        include_str!("../../../td-secret/src/login_tier.rs"),
    ),
    ("pin_sys", include_str!("../../../td-secret/src/pin_sys.rs")),
    (
        "pin_terminal",
        include_str!("../../../td-secret/src/pin_terminal.rs"),
    ),
    (
        "token_check",
        include_str!("../../../td-secret/src/token_check.rs"),
    ),
    ("tpm", include_str!("../../../td-secret/src/tpm.rs")),
    ("store", include_str!("../../../td-secret/src/store.rs")),
    ("sys", include_str!("../../../td-secret/src/sys.rs")),
    (
        "bus_client",
        include_str!("../../../td-busd/src/bus_client.rs"),
    ),
    ("name", include_str!("../../../td-busd/src/name.rs")),
    ("message", include_str!("../../../td-busd/src/message.rs")),
    ("wire", include_str!("../../../td-busd/src/wire.rs")),
    // A private write binds the uid the workload account ledger holds for
    // a declared application.
    (
        "app_policy",
        include_str!("../../../td-busd/src/app_policy.rs"),
    ),
    (
        "workload_accounts",
        include_str!("../../../engine/src/workload_accounts.rs"),
    ),
];

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let mut steps = vec![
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
    for directory in [
        "{src}/td-secret/src",
        "{src}/td-secret/tests",
        "{src}/td-firstboot/src",
        "{src}/td-busd/src",
        "{src}/td-authd/src",
        "{src}/td-authd/tests",
        "{src}/engine/src",
        "{src}/td-tpm/src",
        "{src}/td-tpm/tests",
        "{src}/td-fido/src",
        "{src}/td-fido/tests",
        "{src}/td-fs/src",
        "{src}/td-calendar/src",
        "{root}/test-deps",
    ] {
        steps.push(Step::MkDir {
            path: directory.into(),
        });
    }
    steps.push(Step::MkDir {
        path: "{out}/bin".into(),
    });
    for &(path, content) in [
        ("{src}/td-secret/src/lib.rs", LIB_RS),
        ("{src}/td-secret/src/main.rs", MAIN_RS),
    ]
    .iter()
    .chain(TPM_SOURCES)
    .chain(FIDO_SOURCES)
    .chain(TEST_VECTORS)
    {
        steps.push(Step::WriteFile {
            path: path.into(),
            content: content.into(),
            exec: false,
        });
    }
    for (name, source) in MODULES {
        steps.push(Step::WriteFile {
            path: match *name {
                "secret_sys" => "{src}/td-authd/src/secret_sys.rs".into(),
                "secret_request" => "{src}/td-authd/src/secret_request.rs".into(),
                "consent" => "{src}/td-authd/src/consent.rs".into(),
                "crypto" => "{src}/td-secret/src/crypto.rs".into(),
                "store" => "{src}/td-secret/src/store.rs".into(),
                "bus_client" => "{src}/td-busd/src/bus_client.rs".into(),
                "name" => "{src}/td-busd/src/name.rs".into(),
                "message" => "{src}/td-busd/src/message.rs".into(),
                "wire" => "{src}/td-busd/src/wire.rs".into(),
                "app_policy" => "{src}/td-busd/src/app_policy.rs".into(),
                "workload_accounts" => "{src}/engine/src/workload_accounts.rs".into(),
                _ => format!("{{src}}/td-secret/src/{name}.rs"),
            },
            content: (*source).into(),
            exec: false,
        });
    }
    for (path, source) in [
        // sys.rs's own child, which lib.rs does not declare.
        (
            "{src}/td-secret/src/scm.rs",
            include_str!("../../../td-secret/src/scm.rs"),
        ),
        // store.rs's own child.
        (
            "{src}/td-secret/src/memory.rs",
            include_str!("../../../td-secret/src/memory.rs"),
        ),
        (
            "{src}/td-secret/src/portable_events.rs",
            include_str!("../../../td-secret/src/portable_events.rs"),
        ),
        (
            "{src}/td-secret/src/portable_host.rs",
            include_str!("../../../td-secret/src/portable_host.rs"),
        ),
        (
            "{src}/td-secret/src/portable_lifecycle.rs",
            include_str!("../../../td-secret/src/portable_lifecycle.rs"),
        ),
        (
            "{src}/td-secret/src/portable_notebook.rs",
            include_str!("../../../td-secret/src/portable_notebook.rs"),
        ),
        (
            "{src}/td-secret/src/portable_pass.rs",
            include_str!("../../../td-secret/src/portable_pass.rs"),
        ),
        (
            "{src}/td-secret/src/notebook_wire.rs",
            include_str!("../../../td-secret/src/notebook_wire.rs"),
        ),
        (
            "{src}/td-secret/src/portable_service.rs",
            include_str!("../../../td-secret/src/portable_service.rs"),
        ),
        (
            "{src}/td-secret/src/portable_token_operation.rs",
            include_str!("../../../td-secret/src/portable_token_operation.rs"),
        ),
        (
            "{src}/td-secret/src/portable_service_tokens.rs",
            include_str!("../../../td-secret/src/portable_service_tokens.rs"),
        ),
        (
            "{src}/td-secret/src/portable_store.rs",
            include_str!("../../../td-secret/src/portable_store.rs"),
        ),
        (
            "{src}/td-secret/src/pty_fixture_sys.rs",
            include_str!("../../../td-secret/src/pty_fixture_sys.rs"),
        ),
        (
            "{src}/td-authd/src/primary_account.rs",
            include_str!("../../../td-authd/src/primary_account.rs"),
        ),
        (
            "{src}/td-secret/tests/login_record_vectors.txt",
            include_str!("../../../td-secret/tests/login_record_vectors.txt"),
        ),
        (
            "{src}/td-secret/tests/token_check_vectors.txt",
            include_str!("../../../td-secret/tests/token_check_vectors.txt"),
        ),
        (
            "{src}/td-secret/src/system_vm.rs",
            include_str!("../../../td-secret/src/system_vm.rs"),
        ),
        (
            "{src}/td-secret/src/fido_uhid.rs",
            include_str!("../../../td-secret/src/fido_uhid.rs"),
        ),
        (
            "{src}/td-secret/src/login_vm.rs",
            include_str!("../../../td-secret/src/login_vm.rs"),
        ),
        (
            "{src}/td-secret/src/login_system_vm.rs",
            include_str!("../../../td-secret/src/login_system_vm.rs"),
        ),
        (
            "{src}/td-authd/tests/secret_sys.rs",
            include_str!("../../../td-authd/tests/secret_sys.rs"),
        ),
        (
            "{src}/td-firstboot/src/principals.rs",
            include_str!("../../../td-firstboot/src/principals.rs"),
        ),
        (
            "{src}/td-firstboot/src/principals_tests.rs",
            include_str!("../../../td-firstboot/src/principals_tests.rs"),
        ),
        // The shared consent's hostname rules.
        (
            "{src}/td-firstboot/src/hostname.rs",
            include_str!("../../../td-firstboot/src/hostname.rs"),
        ),
        // The cutover record the paired desktop guests provision.
        (
            "{src}/td-firstboot/src/cutover.rs",
            include_str!("../../../td-firstboot/src/cutover.rs"),
        ),
        // The login directory the TPM desktop guests ensure.
        (
            "{src}/td-firstboot/src/login_directory.rs",
            include_str!("../../../td-firstboot/src/login_directory.rs"),
        ),
        (
            "{src}/engine/src/principals.rs",
            include_str!("../../../engine/src/principals.rs"),
        ),
        // The tier reader's production-appender regression and fixture owner.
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
            "{src}/td-fs/src/temp_dir.rs",
            include_str!("../../../td-fs/src/temp_dir.rs"),
        ),
    ] {
        steps.push(Step::WriteFile {
            path: path.into(),
            content: source.into(),
            exec: false,
        });
    }
    steps.push(Step::WriteFile {
        path: "{src}/engine/src/sha256.rs".into(),
        content: include_str!("../../../engine/src/sha256.rs").into(),
        exec: false,
    });
    // td-fido, the FIDO2 client its token operations run over, then td-tpm,
    // the TPM client its sealed-store formats run over and whose sessions
    // use td-fido, each with the shipped profile; the unwinding test
    // harness links its own copies.
    for (crate_name, source) in [
        ("td_fido", "{src}/td-fido/src/lib.rs"),
        ("td_tpm", "{src}/td-tpm/src/lib.rs"),
    ] {
        for (dir, profile) in [
            ("{root}", &["-C", "opt-level=s", "-C", "panic=abort"][..]),
            ("{root}/test-deps", &[][..]),
        ] {
            let output = format!("{dir}/lib{crate_name}.rlib");
            let fido = format!("td_fido={dir}/libtd_fido.rlib");
            let mut args = vec![
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                crate_name,
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
            ];
            args.extend_from_slice(profile);
            if crate_name == "td_tpm" {
                args.extend_from_slice(&["--extern", &fido]);
            }
            args.extend_from_slice(&["-o", &output, source]);
            steps.push(target_rustc("{src}", rustc, &args).env("SOURCE_DATE_EPOCH", "1"));
        }
    }
    // The library holds every module; the binary only calls its `run`.
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_secret",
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
                "td_tpm={root}/libtd_tpm.rlib",
                "--extern",
                "td_fido={root}/libtd_fido.rlib",
                "-o",
                "{root}/libtd_secret.rlib",
                "{src}/td-secret/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-name",
                "td_secret",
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
                "td_secret={root}/libtd_secret.rlib",
                "-L",
                "dependency={root}",
                "-o",
                "{out}/bin/td-secret",
                "{src}/td-secret/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-secret".into()],
        exec: true,
    });
    steps.push(Step::run("{root}", &["{out}/bin/td-secret", "selftest"]));
    steps.push(
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--test",
                "--crate-name",
                "td_secret_tests",
                "--extern",
                "td_tpm={root}/test-deps/libtd_tpm.rlib",
                "--extern",
                "td_fido={root}/test-deps/libtd_fido.rlib",
                // The in-process TPM oracles need td-vtpm, which this build lacks.
                "--cfg",
                "td_secret_no_vtpm",
                // The VM oracles call the login worker's deployment read from
                // this harness: it must hash a real initramfs in ten seconds.
                // Not `s`: in this crate's harness it hashes as slowly as 0.
                "-C",
                "opt-level=2",
                "-C",
                "debug-assertions=on",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{root}/secret-tests",
                "{src}/td-secret/src/lib.rs",
            ],
        )
        .env("CARGO_MANIFEST_DIR", "{src}/td-secret")
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::run("{root}", &["{root}/secret-tests"]));
    for (crate_name, output, source, externs) in [
        (
            "td_tpm_tests",
            "{root}/tpm-tests",
            "{src}/td-tpm/src/lib.rs",
            &[
                "--extern",
                "td_fido={root}/test-deps/libtd_fido.rlib",
                // The in-process oracle needs td-vtpm, which this build lacks.
                "--cfg",
                "td_tpm_no_vtpm",
            ][..],
        ),
        (
            "td_fido_tests",
            "{root}/fido-tests",
            "{src}/td-fido/src/lib.rs",
            &[][..],
        ),
    ] {
        let mut args = vec!["--edition", "2021", "--test", "--crate-name", crate_name];
        args.extend_from_slice(externs);
        args.extend_from_slice(&[
            "--target",
            "x86_64-unknown-linux-gnu",
            "-C",
            "target-feature=+crt-static",
            "-C",
            "relocation-model=static",
            "-o",
            output,
            source,
        ]);
        steps.push(target_rustc("{src}", rustc, &args).env("SOURCE_DATE_EPOCH", "1"));
        steps.push(Step::run("{root}", &[output]));
    }
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-secret"]));

    Recipe::mesboot("td-secret", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_login_reader_recipes_stage_their_transitive_test_imports() {
        let mut missing = Vec::new();
        for (label, recipe) in [
            ("td-secret", recipe()),
            ("td-authd", crate::catalog::lookup("td-authd").unwrap()),
        ] {
            let written: std::collections::BTreeMap<_, _> = recipe
                .steps
                .iter()
                .flatten()
                .filter_map(|step| match step {
                    Step::WriteFile { path, content, .. } if path.starts_with("{src}/") => {
                        Some((std::path::Path::new(path), content))
                    }
                    _ => None,
                })
                .collect();
            for (path, source) in &written {
                if path.extension().is_none_or(|extension| extension != "rs") {
                    continue;
                }
                for name in crate::source_closure::named(source) {
                    let target = crate::source_closure::normal(&path.parent().unwrap().join(name));
                    if !written.contains_key(target.as_path()) {
                        missing.push(format!(
                            "{label}: {} names {}",
                            path.display(),
                            target.display()
                        ));
                    }
                }
            }
        }
        assert!(missing.is_empty(), "unstaged literal imports: {missing:#?}");
    }

    /// Unoptimized, the harness hashes an initramfs too slowly for the limit
    /// on the login worker's deployment read, which VM oracles call from it.
    /// The assertions an unoptimized build has must stay.
    #[test]
    fn the_test_harness_is_optimized_and_keeps_its_assertions() {
        let recipe = recipe();
        let argv = recipe
            .steps
            .iter()
            .flatten()
            .find_map(|step| match step {
                Step::Run { argv, .. } if argv.iter().any(|arg| arg == "td_secret_tests") => {
                    Some(argv)
                }
                _ => None,
            })
            .unwrap();
        for option in ["opt-level=2", "debug-assertions=on"] {
            assert!(
                argv.windows(2)
                    .any(|pair| pair[0] == "-C" && pair[1] == option),
                "{option}"
            );
        }
    }

    #[test]
    fn embedded_rust_has_no_recipe_substitution_tokens() {
        for step in recipe().steps.iter().flatten() {
            let Step::WriteFile { path, content, .. } = step else {
                continue;
            };
            if !path.ends_with(".rs") {
                continue;
            }
            for token in [
                "{root}",
                "{src}",
                "{out}",
                "{tools}",
                "{jobs}",
                "{in:",
                "{payload:",
            ] {
                assert!(
                    !content.contains(token),
                    "embedded source {path} contains recipe substitution token {token}"
                );
            }
        }
    }

    #[test]
    fn recipe_writes_every_sibling_path_module() {
        let written: Vec<String> = recipe()
            .steps
            .iter()
            .flatten()
            .filter_map(|step| match step {
                Step::WriteFile { path, .. } => Some(path.clone()),
                _ => None,
            })
            .collect();
        for (name, source) in MODULES {
            for marker in ["#[path = \"", "include!(\""] {
                for attribute in source.split(marker).skip(1) {
                    let file = attribute.split('"').next().unwrap_or_default();
                    if file.contains('/') {
                        continue;
                    }
                    let path = format!("{{src}}/td-secret/src/{file}");
                    assert!(written.contains(&path), "{name} declares {file}");
                }
            }
        }
        // lib.rs's own modules, test-only ones included, unless a path names them.
        let lines: Vec<&str> = LIB_RS.lines().collect();
        for (at, line) in lines.iter().enumerate() {
            let declaration = ["pub(crate) ", "pub "]
                .iter()
                .find_map(|visibility| line.strip_prefix(visibility))
                .unwrap_or(line);
            let Some(name) = declaration
                .strip_prefix("mod ")
                .and_then(|n| n.strip_suffix(';'))
            else {
                continue;
            };
            let pathed = lines[..at]
                .iter()
                .rev()
                .take_while(|line| line.starts_with("#["))
                .any(|line| line.starts_with("#[path"));
            let path = format!("{{src}}/td-secret/src/{name}.rs");
            assert!(pathed || written.contains(&path), "lib.rs declares {name}");
        }
    }

    #[test]
    fn recipe_embeds_every_declared_module() {
        let production = LIB_RS.split("#[cfg(test)]").next().unwrap();
        let code = production
            .lines()
            .map(|line| line.split("//").next().unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        let mut words = code.split_whitespace();
        let mut declared = Vec::new();
        while let Some(word) = words.next() {
            if word == "mod" {
                if let Some(name) = words.next().and_then(|name| name.strip_suffix(';')) {
                    declared.push(name);
                }
            }
        }
        let mut embedded: Vec<_> = MODULES.iter().map(|(name, _)| *name).collect();
        embedded.extend(["principals", "hostname", "notebook_wire"]);
        declared.sort_unstable();
        embedded.sort_unstable();
        assert_eq!(declared, embedded);
        for (path, source) in [
            (
                "{src}/td-firstboot/src/principals.rs",
                include_str!("../../../td-firstboot/src/principals.rs"),
            ),
            (
                "{src}/td-firstboot/src/hostname.rs",
                include_str!("../../../td-firstboot/src/hostname.rs"),
            ),
        ] {
            assert!(
                recipe().steps.iter().flatten().any(|step| matches!(step,
                    Step::WriteFile { path: written, content, .. }
                        if written == path && content == source)),
                "{path}"
            );
        }
    }
}
