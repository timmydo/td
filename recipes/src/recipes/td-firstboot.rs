use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// td-firstboot — target-built static binary that mints td's PER-MACHINE identity.
//
// The image is a read-only erofs root that boots any number of machines, so a
// machine-id or SSH host key baked into it would be shared by all of them. Those
// files live on the persistent /var subvolume, /etc reaches each through one
// reviewed symlink (MUTABLE_ETC in system-x86-64.rs), and this program creates them
// on a machine's first boot. Per-file symlinks rather than an /etc overlay: the
// overlay would retire SYSTEM_ETC_RO_MARKER for the whole directory.
//
// SCOPE: the /var side only. td-ssh's `ssh-keygen` mints the Ed25519 key;
// td-secret supplies the shared credential store. The crate is safe std (its entropy is
// /dev/random read as an ordinary file), which keeps it `#![forbid(unsafe_code)]`
// and adds NO target-side unsafe exception to UNSAFE.md.
//
// Why mesboot-style (rustc invoked directly) and static, as for td-util/td-sh: this
// runs at sysinit on a machine whose identity does not exist yet, and a tool that
// needs a dynamic closure to provision the system cannot report why the system has
// none. `+crt-static` pulls libc.a/libm.a and `relocation-model=static` yields a
// classic ET_EXEC with no PT_INTERP; the linker is td-link. The link needs the
// full target toolchain, so the sibling td-firstboot-test carries it.
//
// The crate root declares each sibling module with `mod NAME;`, so a single
// `rustc src/main.rs` pulls them all in — but only if every module file sits beside
// it in {src}. Keep MODULES in sync with `main.rs`'s `mod` lines. td-secret's
// shared `tpm.rs` runs over the sibling crate td-tpm, compiled first as an
// rlib with the binary's profile and passed by `--extern`, after td-fido,
// whose P-256, AES and HMAC-SHA256 td-tpm's sessions use; the link finds
// td-fido by `-L dependency`. td-std, the heap facade the mounted
// td-encoding names, is an rlib passed the same way, as are td-json and
// td-civil, which read a GCE key's expiry.
//
// Every source below is written out with a WriteFile, which the ladder
// `no_bootstrap_step_invokes_host_find_or_xargs` guard scans as a command
// surface. A `.rs` body is read only INSIDE its string literals, so an
// identifier like `Iterator::find` is free; what must not appear is a bare
// `find`/`xargs` in a LITERAL, which reads exactly as a command name would.
// That guard's roster exempts named reviewed bodies from even that, and none
// of td-firstboot's is on it.
pub(crate) const MAIN_RS: &str = include_str!("../../../td-firstboot/src/main.rs");

// (module basename, source text). rustc resolves `mod NAME;` to `{src}/NAME.rs`.
const MODULES: &[(&str, &str)] = &[
    // td-alloc's fallible growth, mounted by path.
    ("allocation", include_str!("../../../td-alloc/src/lib.rs")),
    (
        "app_policy",
        include_str!("../../../td-busd/src/app_policy.rs"),
    ),
    // The workload account ledger principal_store seeds and the
    // application policy reads.
    (
        "workload_accounts",
        include_str!("../../../engine/src/workload_accounts.rs"),
    ),
    // The workload grant table principal_store seeds.
    (
        "workload_grants",
        include_str!("../../../engine/src/workload_grants.rs"),
    ),
    // The Flathub declarations, the applications an install allocates for.
    (
        "flathub_app",
        include_str!("../../../engine/src/flathub_app.rs"),
    ),
    (
        "primary_profile",
        include_str!("../../../td-firstboot/src/primary_profile.rs"),
    ),
    (
        "ssh_policy",
        include_str!("../../../td-firstboot/src/ssh_policy.rs"),
    ),
    (
        "ssh_render",
        include_str!("../../../td-firstboot/src/ssh_render.rs"),
    ),
    (
        "cutover",
        include_str!("../../../td-firstboot/src/cutover.rs"),
    ),
    (
        "devbox",
        include_str!("../../../td-firstboot/src/devbox.rs"),
    ),
    (
        "primary_home",
        include_str!("../../../td-firstboot/src/primary_home.rs"),
    ),
    (
        "hostname",
        include_str!("../../../td-firstboot/src/hostname.rs"),
    ),
    ("saved", include_str!("../../../td-firstboot/src/saved.rs")),
    (
        "login_directory",
        include_str!("../../../td-firstboot/src/login_directory.rs"),
    ),
    (
        "login_state",
        include_str!("../../../td-secret/src/login_state.rs"),
    ),
    (
        "fido_cbor",
        include_str!("../../../td-fido/src/fido_cbor.rs"),
    ),
    (
        "fido_ctap",
        include_str!("../../../td-fido/src/fido_ctap.rs"),
    ),
    (
        "fido_enroll",
        include_str!("../../../td-fido/src/fido_enroll.rs"),
    ),
    ("fido_hid", include_str!("../../../td-fido/src/fido_hid.rs")),
    (
        "fido_metadata",
        include_str!("../../../td-secret/src/fido_metadata.rs"),
    ),
    (
        "application_runtime",
        include_str!("../../../td-firstboot/src/application_runtime.rs"),
    ),
    (
        "application_state",
        include_str!("../../../td-firstboot/src/application_state.rs"),
    ),
    (
        "credentials",
        include_str!("../../../td-firstboot/src/credentials.rs"),
    ),
    ("crypto", include_str!("../../../td-secret/src/crypto.rs")),
    ("tpm", include_str!("../../../td-secret/src/tpm.rs")),
    (
        "secret_store",
        include_str!("../../../td-secret/src/store.rs"),
    ),
    (
        "machineid",
        include_str!("../../../td-firstboot/src/machineid.rs"),
    ),
    (
        "metadata",
        include_str!("../../../td-firstboot/src/metadata.rs"),
    ),
    (
        "encoding",
        include_str!("../../../td-encoding/src/encoding.rs"),
    ),
    ("http", include_str!("../../../td-firstboot/src/http.rs")),
    ("cloud", include_str!("../../../td-firstboot/src/cloud.rs")),
    (
        "mounts",
        include_str!("../../../td-firstboot/src/mounts.rs"),
    ),
    (
        "principals",
        include_str!("../../../td-firstboot/src/principals.rs"),
    ),
    (
        "principal_store",
        include_str!("../../../td-firstboot/src/principal_store.rs"),
    ),
];

/// td-json and td-civil, which read a GCE key's expiry, with the td-alloc
/// and td-calendar each is built over: every production file but
/// td-alloc's `lib.rs`, which MODULES stages.
const EXPIRY: &[(&str, &str)] = &[
    (
        "{src}/td-alloc/src/budget.rs",
        include_str!("../../../td-alloc/src/budget.rs"),
    ),
    (
        "{src}/td-alloc/src/owned.rs",
        include_str!("../../../td-alloc/src/owned.rs"),
    ),
    (
        "{src}/td-alloc/src/raw.rs",
        include_str!("../../../td-alloc/src/raw.rs"),
    ),
    (
        "{src}/td-alloc/src/storage.rs",
        include_str!("../../../td-alloc/src/storage.rs"),
    ),
    (
        "{src}/td-calendar/src/gregorian.rs",
        include_str!("../../../td-calendar/src/gregorian.rs"),
    ),
    (
        "{src}/td-calendar/src/lib.rs",
        include_str!("../../../td-calendar/src/lib.rs"),
    ),
    (
        "{src}/td-calendar/src/monotonic.rs",
        include_str!("../../../td-calendar/src/monotonic.rs"),
    ),
    (
        "{src}/td-civil/src/lib.rs",
        include_str!("../../../td-civil/src/lib.rs"),
    ),
    (
        "{src}/td-civil/src/tzif.rs",
        include_str!("../../../td-civil/src/tzif.rs"),
    ),
    (
        "{src}/td-json/src/arena.rs",
        include_str!("../../../td-json/src/arena.rs"),
    ),
    (
        "{src}/td-json/src/arena_emit.rs",
        include_str!("../../../td-json/src/arena_emit.rs"),
    ),
    (
        "{src}/td-json/src/lib.rs",
        include_str!("../../../td-json/src/lib.rs"),
    ),
    (
        "{src}/td-json/src/retain.rs",
        include_str!("../../../td-json/src/retain.rs"),
    ),
    (
        "{src}/td-json/src/scan.rs",
        include_str!("../../../td-json/src/scan.rs"),
    ),
    (
        "{src}/td-json/src/string.rs",
        include_str!("../../../td-json/src/string.rs"),
    ),
    (
        "{src}/td-json/src/string_array.rs",
        include_str!("../../../td-json/src/string_array.rs"),
    ),
];

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let mut steps = Vec::new();
    // The KVM node grant td-seatd shares.
    let kvm_node =
        crate::shared::direct_td_kvm_node(rustc, include_str!("../../../td-kvm-node/src/lib.rs"));
    steps.extend(
        crate::shared::direct_td_std(rustc)
            .into_iter()
            .chain(crate::shared::direct_device_numbers(
                rustc,
                include_str!("../../../td-fs/src/device.rs"),
                "{src}/td-fs/src/device.rs",
            ))
            .chain(kvm_node),
    );
    for directory in [
        "{out}/bin",
        "{src}/td-firstboot/src",
        "{src}/td-busd/src",
        "{src}/td-secret/src",
        "{src}/td-authd/src",
        "{src}/engine/src",
        "{src}/td-tpm/src",
        "{src}/td-fido/src",
        "{src}/td-alloc/src",
    ] {
        steps.push(Step::MkDir {
            path: directory.into(),
        });
    }
    steps.push(Step::WriteFile {
        path: "{src}/td-firstboot/src/main.rs".into(),
        content: MAIN_RS.into(),
        exec: false,
    });
    // Every module `main.rs` declares must sit beside it so `rustc src/main.rs`
    // can resolve `mod NAME;` from the filesystem.
    for (name, source) in MODULES {
        steps.push(Step::WriteFile {
            path: match *name {
                "allocation" => "{src}/td-alloc/src/lib.rs".into(),
                "app_policy" => "{src}/td-busd/src/app_policy.rs".into(),
                "fido_cbor" => "{src}/td-fido/src/fido_cbor.rs".into(),
                "fido_ctap" => "{src}/td-fido/src/fido_ctap.rs".into(),
                "fido_enroll" => "{src}/td-fido/src/fido_enroll.rs".into(),
                "fido_hid" => "{src}/td-fido/src/fido_hid.rs".into(),
                "fido_metadata" => "{src}/td-secret/src/fido_metadata.rs".into(),
                "login_state" => "{src}/td-secret/src/login_state.rs".into(),
                "tpm" => "{src}/td-secret/src/tpm.rs".into(),
                "crypto" => "{src}/td-secret/src/crypto.rs".into(),
                "secret_store" => "{src}/td-secret/src/store.rs".into(),
                "encoding" => "{src}/td-encoding/src/encoding.rs".into(),
                "workload_accounts" => "{src}/engine/src/workload_accounts.rs".into(),
                "workload_grants" => "{src}/engine/src/workload_grants.rs".into(),
                "flathub_app" => "{src}/engine/src/flathub_app.rs".into(),
                _ => format!("{{src}}/td-firstboot/src/{name}.rs"),
            },
            content: (*source).into(),
            exec: false,
        });
    }
    steps.push(Step::WriteFile {
        path: "{src}/td-authd/src/primary_account.rs".into(),
        content: include_str!("../../../td-authd/src/primary_account.rs").into(),
        exec: false,
    });
    steps.push(Step::WriteFile {
        path: "{src}/td-fs/src/temp_dir.rs".into(),
        content: include_str!("../../../td-fs/src/temp_dir.rs").into(),
        exec: false,
    });
    steps.push(Step::WriteFile {
        path: "{src}/engine/src/principals.rs".into(),
        content: include_str!("../../../engine/src/principals.rs").into(),
        exec: false,
    });
    steps.push(Step::WriteFile {
        path: "{src}/engine/src/sha256.rs".into(),
        content: include_str!("../../../engine/src/sha256.rs").into(),
        exec: false,
    });
    // td-secret's store crypto and store mount td-fido's HMAC-SHA256 and
    // root admission by path; td-tpm's rlib needs the rest of td-fido's
    // production files (the CTAP modules above among them), and td-tpm's.
    for (path, content) in [
        (
            "{src}/td-fido/src/hmac.rs",
            include_str!("../../../td-fido/src/hmac.rs"),
        ),
        (
            "{src}/td-fido/src/root.rs",
            include_str!("../../../td-fido/src/root.rs"),
        ),
        // td-secret's store.rs compiles its memory rules by path.
        (
            "{src}/td-secret/src/memory.rs",
            include_str!("../../../td-secret/src/memory.rs"),
        ),
        (
            "{src}/td-fido/src/lib.rs",
            include_str!("../../../td-fido/src/lib.rs"),
        ),
        (
            "{src}/td-fido/src/crypto.rs",
            include_str!("../../../td-fido/src/crypto.rs"),
        ),
        (
            "{src}/td-fido/src/fido_aes.rs",
            include_str!("../../../td-fido/src/fido_aes.rs"),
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
            "{src}/td-fido/src/fido_disk.rs",
            include_str!("../../../td-fido/src/fido_disk.rs"),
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
        // Named by lib.rs's #[path] for its tests; the rlib leaves it out.
        (
            "{src}/td-tpm/src/tests/emulator.rs",
            include_str!("../../../td-tpm/src/tests/emulator.rs"),
        ),
    ]
    .into_iter()
    .chain(EXPIRY.iter().copied())
    {
        steps.push(Step::WriteFile {
            path: path.into(),
            content: content.into(),
            exec: false,
        });
    }
    for (name, externs, source) in [
        ("td_fido", &[][..], "{src}/td-fido/src/lib.rs"),
        (
            "td_tpm",
            &["--extern", "td_fido={root}/libtd_fido.rlib"][..],
            "{src}/td-tpm/src/lib.rs",
        ),
        ("td_calendar", &[], "{src}/td-calendar/src/lib.rs"),
        (
            "td_civil",
            &[
                "--extern",
                "td_calendar={root}/libtd_calendar.rlib",
                "--extern",
                "td_std={root}/libtd_std.rlib",
            ],
            "{src}/td-civil/src/lib.rs",
        ),
        (
            "td_alloc",
            &["--extern", "td_std={root}/libtd_std.rlib"],
            "{src}/td-alloc/src/owned.rs",
        ),
        (
            "td_json",
            &[
                "--extern",
                "td_alloc={root}/libtd_alloc.rlib",
                "--extern",
                "td_std={root}/libtd_std.rlib",
            ],
            "{src}/td-json/src/lib.rs",
        ),
    ] {
        let output = format!("{{root}}/lib{name}.rlib");
        let mut args = vec![
            "--edition",
            "2021",
            "--crate-type",
            "rlib",
            "--crate-name",
            name,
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
        ];
        args.extend_from_slice(externs);
        args.extend_from_slice(&["-o", &output, source]);
        steps.push(target_rustc("{src}", rustc, &args).env("SOURCE_DATE_EPOCH", "1"));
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
                "--extern",
                "td_tpm={root}/libtd_tpm.rlib",
                "--extern",
                "td_std={root}/libtd_std.rlib",
                "--extern",
                "td_kvm_node={src}/libtd_kvm_node.rlib",
                "--extern",
                "td_civil={root}/libtd_civil.rlib",
                "--extern",
                "td_json={root}/libtd_json.rlib",
                "--extern",
                "td_fs={src}/libtd_fs.rlib",
                "-L",
                "dependency={src}",
                // The libraries' own dependencies are found here.
                "-L",
                "dependency={root}",
                "-o",
                "{out}/bin/td-firstboot",
                "{src}/td-firstboot/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-firstboot".into()],
        exec: true,
    });
    // Compile the reservation fixtures with the same target toolchain; only
    // the production binary and its debug companion enter the output.
    for (name, source) in [
        (
            "principals_tests",
            include_str!("../../../td-firstboot/src/principals_tests.rs"),
        ),
        (
            "principal_store_tests",
            include_str!("../../../td-firstboot/src/principal_store_tests.rs"),
        ),
    ] {
        steps.push(Step::WriteFile {
            path: format!("{{src}}/td-firstboot/src/{name}.rs"),
            content: source.into(),
            exec: false,
        });
    }
    steps.push(Step::WriteFile {
        path: "{src}/principal-tests.rs".into(),
        content: "#![allow(dead_code)]\nconst DEFAULT_STATE_DIR: &str = \"/var/lib/td\";\n#[path = \"td-alloc/src/lib.rs\"] mod allocation;\n#[path = \"td-busd/src/app_policy.rs\"] mod app_policy;\n#[path = \"engine/src/workload_accounts.rs\"] mod workload_accounts;\n#[path = \"engine/src/workload_grants.rs\"] mod workload_grants;\n#[path = \"engine/src/flathub_app.rs\"] mod flathub_app;\n#[path = \"td-firstboot/src/principals.rs\"] mod principals;\n#[path = \"td-firstboot/src/principal_store.rs\"] mod principal_store;\n".into(),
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
                "td_principals_tests",
                "--extern",
                "td_std={root}/libtd_std.rlib",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{root}/principal-tests",
                "{src}/principal-tests.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
    );
    steps.push(Step::run("{root}", &["{root}/principal-tests"]));

    // Fail closed on any interpreter/needed/rpath: this runs before the machine has
    // an identity, and a provisioning tool that cannot start has nothing to report
    // its own failure with.
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-firstboot"]));

    Recipe::mesboot("td-firstboot", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shared::{
        TD_DEVBOX_HOST_KEY_PREFIX, TD_DEVBOX_KEPT_MARKER, TD_DEVBOX_PUSH_KEY_PREFIX,
        TD_FIRSTBOOT_HOST_KEY_PREFIX, TD_FIRSTBOOT_NEW_MARKER, TD_FIRSTBOOT_STABLE_MARKER,
        TD_PRINCIPALS_MARKER,
    };

    /// Read a `const NAME: &str = "…";` value straight out of the embedded source.
    /// The shipped binary is built from that text, so this is what the running
    /// program will actually use — not a second declaration that could drift.
    fn source_const<'a>(source: &'a str, name: &str) -> Option<&'a str> {
        let (_, after) = source.split_once(&format!("const {name}: &str = \""))?;
        let (value, _) = after.split_once('"')?;
        Some(value)
    }

    /// The markers are a contract between three places: this crate's `ladder`
    /// consts, the td-vmm oracle that greps for them, and the SEPARATE td-firstboot
    /// crate that prints them. Only the first two share a declaration, so the third
    /// is checked by reading the literals back out of the source the recipe embeds.
    #[test]
    fn the_shipped_binary_prints_the_markers_the_ladder_declares() {
        for (name, marker) in [
            ("NEW_MARKER", TD_FIRSTBOOT_NEW_MARKER),
            ("STABLE_MARKER", TD_FIRSTBOOT_STABLE_MARKER),
            ("PRINCIPALS_MARKER", TD_PRINCIPALS_MARKER),
            ("HOST_KEY_PREFIX", TD_FIRSTBOOT_HOST_KEY_PREFIX),
            ("DEVBOX_HOST_KEY_PREFIX", TD_DEVBOX_HOST_KEY_PREFIX),
            ("DEVBOX_PUSH_KEY_PREFIX", TD_DEVBOX_PUSH_KEY_PREFIX),
            ("DEVBOX_KEPT_MARKER", TD_DEVBOX_KEPT_MARKER),
        ] {
            assert_eq!(
                source_const(MAIN_RS, name),
                Some(marker),
                "td-firstboot's `{name}` and the ladder const the oracle greps for have drifted \
                 (or the const was renamed); the boot would emit a marker nothing is looking for"
            );
        }
    }

    #[test]
    fn templates_match_the_application_scoped_configuration_grants() {
        let root = source_const(MAIN_RS, "APPLICATION_CONFIG_ROOT").unwrap();
        for name in ["mail", "news"] {
            let permissions = crate::catalog::lookup(name)
                .unwrap()
                .application_permissions
                .unwrap();
            assert!(permissions.filesystems().next().is_none());
            let path = format!("{root}/td-{name}");
            td_engine::workload_grants::validate_directory(
                td_engine::workload_accounts::Kind::Application,
                name,
                path.as_bytes(),
            )
            .unwrap();
            assert!(td_engine::workload_grants::validate_path(path.as_bytes()).is_err());
            assert!(include_str!("../../../td-firstboot/src/principal_store.rs")
                .contains(&format!("(\"{name}\", \"{path}\")")));
        }
    }

    /// `mod NAME;` and the files written beside `main.rs` must be the same set: a
    /// module declared but not written fails the build with a confusing rustc
    /// "file not found", and a file written but not declared is dead weight in the
    /// derivation.
    #[test]
    fn every_declared_module_is_written_beside_main_rs() {
        let mut declared: Vec<&str> = MAIN_RS
            .lines()
            .filter_map(|line| line.trim().strip_prefix("mod "))
            .filter_map(|rest| rest.strip_suffix(';'))
            .collect();
        declared.sort_unstable();
        let mut written: Vec<&str> = MODULES.iter().map(|(name, _)| *name).collect();
        written.sort_unstable();
        assert_eq!(
            declared, written,
            "MODULES and main.rs's `mod` lines disagree"
        );
    }

    /// The rustc invocation must be flag-for-flag the one td-util already uses.
    /// That recipe's output is a proven static ET_EXEC with an empty closure, and
    /// this link cannot be tried on a host without the target toolchain — so
    /// agreeing with the known-good command line is the strongest check available
    /// per-change, and a mistyped or dropped flag reds here instead of in a full-toolchain
    /// image build.
    #[test]
    fn the_rustc_link_matches_the_proven_td_util_one() {
        fn rustc_argv(stem: &str) -> Vec<String> {
            let recipe = crate::catalog::lookup(stem).unwrap_or_else(|| unreachable!("{stem}"));
            for step in recipe.steps.unwrap_or_default() {
                if let Step::Run { argv, .. } = step {
                    if argv.iter().any(|arg| arg.ends_with("/bin/rustc"))
                        && argv.iter().any(|arg| arg.starts_with("{out}/bin/"))
                    {
                        return argv;
                    }
                }
            }
            Vec::new()
        }
        let mine = rustc_argv("td-firstboot");
        let proven = rustc_argv("td-util");
        assert!(
            !mine.is_empty() && !proven.is_empty(),
            "no rustc step found"
        );
        // The ONLY differences may be the output path, the crate root,
        // each binary's named `--extern` and the `-L dependency` that finds
        // their own dependencies; every other argument is toolchain/link configuration and
        // must match.
        let mut mine = mine;
        for (flag, value) in [
            ("--extern", "td_tpm={root}/libtd_tpm.rlib"),
            ("--extern", "td_std={root}/libtd_std.rlib"),
            ("--extern", "td_kvm_node={src}/libtd_kvm_node.rlib"),
            ("--extern", "td_civil={root}/libtd_civil.rlib"),
            ("--extern", "td_json={root}/libtd_json.rlib"),
            ("--extern", "td_fs={src}/libtd_fs.rlib"),
            ("-L", "dependency={src}"),
            ("-L", "dependency={root}"),
        ] {
            let at = mine
                .iter()
                .position(|arg| arg == value)
                .unwrap_or_else(|| unreachable!("the td-firstboot link has no {value}"));
            let flag_at = at
                .checked_sub(1)
                .unwrap_or_else(|| panic!("{value} is the first rustc argument, not a {flag}"));
            assert_eq!(mine.get(flag_at).map(String::as_str), Some(flag));
            mine.drain(flag_at..=at);
        }
        let mut proven = proven;
        for library in [
            "td_civil={src}/libtd_civil.rlib",
            "td_civil_std={src}/libtd_civil_std.rlib",
            "td_primitives={src}/libtd_primitives.rlib",
            "td_fs={src}/libtd_fs.rlib",
            "td_std={src}/libtd_std.rlib",
        ] {
            let at = proven.iter().position(|arg| arg == library).unwrap();
            let flag_at = at.checked_sub(1).unwrap();
            assert_eq!(proven.get(flag_at).map(String::as_str), Some("--extern"));
            proven.drain(flag_at..=at);
        }
        let search = proven
            .iter()
            .position(|arg| arg == "dependency={src}")
            .unwrap();
        assert_eq!(proven.get(search - 1).map(String::as_str), Some("-L"));
        proven.drain(search - 1..=search);
        let normalize = |argv: Vec<String>| -> Vec<String> {
            argv.into_iter()
                .map(|arg| {
                    if arg.ends_with("/bin/td-util") || arg.ends_with("/bin/td-firstboot") {
                        "{out}/bin/<crate>".to_string()
                    } else if arg.ends_with("/main.rs") {
                        "{src}/td-firstboot/src/main.rs".to_string()
                    } else {
                        arg
                    }
                })
                .collect()
        };
        assert_eq!(
            normalize(mine),
            normalize(proven),
            "the td-firstboot rustc link diverges from td-util's proven static one"
        );
    }

    /// The static link is the whole reason this is a mesboot recipe rather than a
    /// `Recipe::rust` one; losing either flag would silently ship a dynamic binary
    /// that cannot run before the closure is reachable.
    #[test]
    fn the_binary_is_linked_static_and_asserted_static() {
        let recipe = recipe();
        let steps = recipe.steps.unwrap_or_default();
        let flags: Vec<String> = steps
            .iter()
            .flat_map(|step| match step {
                Step::Run { argv, .. } => argv.clone(),
                _ => Vec::new(),
            })
            .collect();
        for flag in ["target-feature=+crt-static", "relocation-model=static"] {
            assert!(
                flags.iter().any(|arg| arg == flag),
                "the rustc link dropped `{flag}`"
            );
        }
        assert!(
            steps
                .iter()
                .any(|step| matches!(step, Step::AssertStatic { .. })),
            "nothing asserts the shipped td-firstboot has an empty runtime closure"
        );
    }
}
