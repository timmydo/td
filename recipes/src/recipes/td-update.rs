use crate::shared::{direct_td_std, split_target_debug, target_rustc};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

const ADMIN_RS: &str = include_str!("../../../td-update/src/admin.rs");
const OFFICIAL_ROOT: &str = include_str!("../../../td-update/src/official.root");
const RECOVERY_RS: &str = include_str!("../../../td-update/src/publisher_recovery.rs");
const PRIMARY_ACCOUNT_RS: &str = include_str!("../../../td-authd/src/primary_account.rs");
const SERVICES_RS: &str = include_str!("../../../td-update/src/services.rs");
const SERVICE_STORE_RS: &str = include_str!("../../../td-update/src/service_store.rs");
const IMAGE_RUNTIME: &str = include_str!("../../../td-update/src/image-runtime.txt");
const SERVICE_BUNDLE_RS: &str = include_str!("../../../engine/src/service_bundle.rs");
const BUNDLE_TREE_RS: &str = include_str!("../../../engine/src/bundle_tree.rs");
const NAR_RS: &str = include_str!("../../../engine/src/nar.rs");
const ALLOCATION_RS: &str = include_str!("../../../td-alloc/src/lib.rs");
const APPLY_RS: &str = include_str!("../../../td-update/src/apply.rs");
const UPSTREAM_RS: &str = include_str!("../../../td-update/src/upstream.rs");
const SHA256_RS: &str = include_str!("../../../engine/src/sha256.rs");
const PROTOCOL_RS: &str = include_str!("../../../td-boot/src/protocol.rs");
const NATIVE_CACHE_RS: &str = include_str!("../../../engine/src/native_cache.rs");
const TEMP_DIR_RS: &str = include_str!("../../../td-fs/src/temp_dir.rs");
const PRIVATE_DIR_RS: &str = include_str!("../../../td-fs/src/private_dir.rs");

const BOOT_INFO_RS: &str = include_str!("../../../engine/src/boot_info.rs");
const BOOT_INFO_SOURCE_RS: &str = include_str!("../../../engine/src/boot_info_source.rs");
const CPIO_RS: &str = include_str!("../../../engine/src/cpio.rs");
const CALENDAR_RS: &str = include_str!("../../../td-calendar/src/gregorian.rs");
const MAIN_RS: &str = include_str!("../../../td-update/src/main.rs");

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let [directory, source, library] = direct_td_std(rustc);
    let steps = vec![
        directory,
        source,
        library,
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::WriteFile {
            path: "{src}/td-update/src/services.rs".into(),
            content: SERVICES_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/service_store.rs".into(),
            content: SERVICE_STORE_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/image-runtime.txt".into(),
            content: IMAGE_RUNTIME.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/service_bundle.rs".into(),
            content: SERVICE_BUNDLE_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/bundle_tree.rs".into(),
            content: BUNDLE_TREE_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/nar.rs".into(),
            content: NAR_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-alloc/src/lib.rs".into(),
            content: ALLOCATION_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/admin.rs".into(),
            content: ADMIN_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/official.root".into(),
            content: OFFICIAL_ROOT.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/publisher_recovery.rs".into(),
            content: RECOVERY_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-authd/src/primary_account.rs".into(),
            content: PRIMARY_ACCOUNT_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/main.rs".into(),
            content: MAIN_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/apply.rs".into(),
            content: APPLY_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-update/src/upstream.rs".into(),
            content: UPSTREAM_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/boot_info.rs".into(),
            content: BOOT_INFO_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/boot_info_source.rs".into(),
            content: BOOT_INFO_SOURCE_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/cpio.rs".into(),
            content: CPIO_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-calendar/src/gregorian.rs".into(),
            content: CALENDAR_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/sha256.rs".into(),
            content: SHA256_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-boot/src/protocol.rs".into(),
            content: PROTOCOL_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-fs/src/private_dir.rs".into(),
            content: PRIVATE_DIR_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/td-fs/src/temp_dir.rs".into(),
            content: TEMP_DIR_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/engine/src/native_cache.rs".into(),
            content: NATIVE_CACHE_RS.into(),
            exec: false,
        },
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
                "-C",
                "panic=abort",
                "--extern",
                "td_std={root}/libtd_std.rlib",
                "-o",
                "{out}/bin/td-update",
                "{src}/td-update/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        Step::Symlink {
            target: "td-update".into(),
            link: "{out}/bin/td-admin".into(),
        },
        Step::Require {
            paths: vec!["{out}/bin/td-update".into()],
            exec: true,
        },
        split_target_debug("{out}"),
        Step::Require {
            paths: vec![
                "{out}/lib/debug/bin/td-update.debug".into(),
                "{out}/lib/debug/.td-assembly-exception".into(),
            ],
            exec: false,
        },
        Step::assert_static(&["{out}/bin/td-update"]),
        Step::run("{out}", &["{out}/bin/td-update", "--help"]),
        Step::run("{out}", &["{out}/bin/td-admin", "--help"]),
    ];

    Recipe::mesboot("td-update", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            "exec \"$TD_RECIPE_EVAL\" check-run td-update 1\n",
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires host rustc"]
    fn the_recipe_stages_a_complete_compilable_source_tree() {
        let scratch = crate::test_temp::TempDir::new("td-update-recipe").unwrap();
        let root = scratch.path();
        for step in recipe().steps.unwrap() {
            if let Step::WriteFile { path, content, .. } = step {
                if let Some(relative) = path.strip_prefix("{src}/") {
                    let path = root.join(relative);
                    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                    std::fs::write(path, content).unwrap();
                }
            }
        }
        for args in [
            &[
                "--crate-type=rlib",
                "--crate-name=td_std",
                "td-std/src/lib.rs",
                "-o",
                "libtd_std.rmeta",
            ][..],
            &[
                "--extern=td_std=libtd_std.rmeta",
                "td-update/src/main.rs",
                "-o",
                "update.rmeta",
            ],
        ] {
            let result = std::process::Command::new("rustc")
                .current_dir(root)
                .args(["--edition=2021", "--emit=metadata"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                result.status.success(),
                "{}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
    }
}
