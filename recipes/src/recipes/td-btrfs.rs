use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// Target-built static td-btrfs (td-btrfs/DESIGN.md): `mkfs.btrfs`, which the
// system image ships for td-install and the live profile, and the check, list
// and restore verbs the recipe and host oracles read volumes back with. One
// ELF serves both names by its argv[0]; `bin/mkfs.btrfs` links it. Build the
// portable format library before the I/O library and the command.
const SOURCES: &[(&str, &str)] = &[
    (
        "{src}/td-btrfs-format/src/lib.rs",
        include_str!("../../../td-btrfs-format/src/lib.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/crc32c.rs",
        include_str!("../../../td-btrfs-format/src/crc32c.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/format.rs",
        include_str!("../../../td-btrfs-format/src/format.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/identity.rs",
        include_str!("../../../td-btrfs-format/src/identity.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/fstree.rs",
        include_str!("../../../td-btrfs-format/src/fstree.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/layout.rs",
        include_str!("../../../td-btrfs-format/src/layout.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/ranges.rs",
        include_str!("../../../td-btrfs-format/src/ranges.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/superblock.rs",
        include_str!("../../../td-btrfs-format/src/superblock.rs"),
    ),
    (
        "{src}/td-btrfs-format/src/tree.rs",
        include_str!("../../../td-btrfs-format/src/tree.rs"),
    ),
    (
        "{src}/td-btrfs/src/lib.rs",
        include_str!("../../../td-btrfs/src/lib.rs"),
    ),
    (
        "{src}/td-btrfs/src/main.rs",
        include_str!("../../../td-btrfs/src/main.rs"),
    ),
    (
        "{src}/td-btrfs/src/check.rs",
        include_str!("../../../td-btrfs/src/check.rs"),
    ),
    (
        "{src}/td-btrfs/src/export.rs",
        include_str!("../../../td-btrfs/src/export.rs"),
    ),
    (
        "{src}/td-btrfs/src/format.rs",
        include_str!("../../../td-btrfs/src/format.rs"),
    ),
    (
        "{src}/td-btrfs/src/fs.rs",
        include_str!("../../../td-btrfs/src/fs.rs"),
    ),
    (
        "{src}/td-btrfs/src/mkfs.rs",
        include_str!("../../../td-btrfs/src/mkfs.rs"),
    ),
    (
        "{src}/td-btrfs/src/read.rs",
        include_str!("../../../td-btrfs/src/read.rs"),
    ),
    (
        "{src}/td-btrfs/src/source.rs",
        include_str!("../../../td-btrfs/src/source.rs"),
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
            path: "{src}/td-btrfs-format/src".into(),
        },
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::MkDir {
            path: "{src}/td-btrfs/src".into(),
        },
    ];
    for (path, content) in SOURCES {
        steps.push(Step::WriteFile {
            path: (*path).into(),
            content: (*content).into(),
            exec: false,
        });
    }
    // Mirror the crate's [profile.release]: opt-level 2, abort on panic.
    let profile = [
        "--edition",
        "2021",
        "-C",
        "opt-level=2",
        "--target",
        "x86_64-unknown-linux-gnu",
        "-C",
        "target-feature=+crt-static",
        "-C",
        "relocation-model=static",
        "-C",
        "panic=abort",
        "-L",
        "dependency={root}",
    ];
    let builds: &[&[&str]] = &[
        &[
            "--crate-type",
            "rlib",
            "--crate-name",
            "td_btrfs_format",
            "--extern",
            "td_std={root}/libtd_std.rlib",
            "-o",
            "{root}/libtd_btrfs_format.rlib",
            "{src}/td-btrfs-format/src/lib.rs",
        ],
        &[
            "--crate-type",
            "rlib",
            "--crate-name",
            "td_btrfs",
            "--extern",
            "td_btrfs_format={root}/libtd_btrfs_format.rlib",
            "-o",
            "{root}/libtd_btrfs.rlib",
            "{src}/td-btrfs/src/lib.rs",
        ],
        &[
            "--crate-name",
            "td_btrfs_bin",
            "--extern",
            "td_btrfs={root}/libtd_btrfs.rlib",
            "-o",
            "{out}/bin/td-btrfs",
            "{src}/td-btrfs/src/main.rs",
        ],
    ];
    for build in builds {
        let mut args = profile.to_vec();
        args.extend_from_slice(build);
        steps.push(target_rustc("{src}", rustc, &args).env("SOURCE_DATE_EPOCH", "1"));
    }
    steps.push(Step::Symlink {
        target: "td-btrfs".into(),
        link: "{out}/bin/mkfs.btrfs".into(),
    });
    steps.push(Step::Require {
        paths: vec!["{out}/bin/td-btrfs".into()],
        exec: true,
    });
    steps.push(split_target_debug("{out}"));
    steps.push(Step::assert_static(&["{out}/bin/td-btrfs"]));

    Recipe::mesboot("td-btrfs", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    #[test]
    fn every_crate_source_is_staged() {
        crate::shared::assert_sibling_sources_staged(
            super::recipe(),
            &["td-btrfs", "td-btrfs-format", "td-std"],
        );
    }
}
