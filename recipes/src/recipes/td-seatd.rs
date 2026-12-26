use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

const MAIN_RS: &str = include_str!("../../../td-seatd/src/main.rs");

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let [directory, facade, compile_facade] = crate::shared::direct_td_std(rustc);
    let [device_source, device_library] = crate::shared::direct_device_numbers(
        rustc,
        include_str!("../../../td-fs/src/device.rs"),
        "{src}/device.rs",
    );
    let [power_source, power_library] =
        crate::shared::direct_td_power(rustc, include_str!("../../../td-power/src/lib.rs"));
    let [kvm_source, kvm_library] =
        crate::shared::direct_td_kvm_node(rustc, include_str!("../../../td-kvm-node/src/lib.rs"));
    let steps = vec![
        device_source,
        device_library,
        kvm_source,
        kvm_library,
        power_source,
        power_library,
        directory,
        facade,
        compile_facade,
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::WriteFile {
            path: "{src}/main.rs".into(),
            content: MAIN_RS.into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/power.rs".into(),
            content: include_str!("../../../td-seatd/src/power.rs").into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/allocation.rs".into(),
            content: include_str!("../../../td-alloc/src/lib.rs").into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/hid_descriptor.rs".into(),
            content: include_str!("../../../td-fido/src/hid_descriptor.rs").into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/security_key.rs".into(),
            content: include_str!("../../../td-fido/shared/security_key.rs").into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/render_node.rs".into(),
            content: include_str!("../../../engine/src/render_node.rs").into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/workload_accounts.rs".into(),
            content: include_str!("../../../engine/src/workload_accounts.rs").into(),
            exec: false,
        },
        Step::WriteFile {
            path: "{src}/backlight.rs".into(),
            content: include_str!("../../../td-backlight/src/lib.rs").into(),
            exec: false,
        },
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_backlight",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_backlight.rlib",
                "{src}/backlight.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_fs={src}/libtd_fs.rlib",
                "-L",
                "dependency={src}",
                "--extern",
                "td_backlight={src}/libtd_backlight.rlib",
                "--extern",
                "td_kvm_node={src}/libtd_kvm_node.rlib",
                "--extern",
                "td_power={src}/libtd_power.rlib",
                "--extern",
                "td_std={root}/libtd_std.rlib",
                "--cfg",
                "feature=\"target-recipe\"",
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
                "-o",
                "{out}/bin/td-seatd",
                "{src}/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        Step::Require {
            paths: vec!["{out}/bin/td-seatd".into()],
            exec: true,
        },
        split_target_debug("{out}"),
        Step::assert_static(&["{out}/bin/td-seatd"]),
    ];

    Recipe::mesboot("td-seatd", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::super::system_x86_64::AUDIO_RUNTIME;
    use super::*;

    #[test]
    fn recipe_embeds_the_linted_crate_source() {
        let steps = recipe().steps.expect("td-seatd steps");
        let production = MAIN_RS
            .split("\n#[cfg(test)]")
            .next()
            .expect("td-seatd production source");
        assert!(steps.iter().any(|step| {
            matches!(
                step,
                Step::WriteFile { path, content, .. }
                    if path == "{src}/main.rs" && content == MAIN_RS
            )
        }));
        assert!(production.contains("#![forbid(unsafe_code)]"));
        assert!(steps.iter().any(|step| matches!(step, Step::Run { argv, .. }
            if argv.iter().any(|arg| arg == "{out}/bin/td-seatd")
                && argv.windows(2).any(|pair| pair == ["--extern", "td_kvm_node={src}/libtd_kvm_node.rlib"])
                && argv.windows(2).any(|pair| pair == ["--extern", "td_fs={src}/libtd_fs.rlib"])
                && argv.windows(2).any(|pair| pair == ["-L", "dependency={src}"])
                && argv.windows(2).any(|pair| pair == ["--extern", "td_power={src}/libtd_power.rlib"])
                && argv.windows(2).any(|pair| pair == ["--extern", "td_std={root}/libtd_std.rlib"])
                && argv.windows(2).any(|pair| pair == ["--cfg", "feature=\"target-recipe\""])
        )));
        for name in [
            "allocation",
            "hid_descriptor",
            "power",
            "render_node",
            "security_key",
            "workload_accounts",
        ] {
            assert!(production.contains(&format!("mod {name};")));
        }
        for (file, source) in [
            (
                "{src}/power.rs",
                include_str!("../../../td-seatd/src/power.rs"),
            ),
            (
                "{src}/allocation.rs",
                include_str!("../../../td-alloc/src/lib.rs"),
            ),
            (
                "{src}/hid_descriptor.rs",
                include_str!("../../../td-fido/src/hid_descriptor.rs"),
            ),
            (
                "{src}/security_key.rs",
                include_str!("../../../td-fido/shared/security_key.rs"),
            ),
            (
                "{src}/render_node.rs",
                include_str!("../../../engine/src/render_node.rs"),
            ),
            (
                "{src}/workload_accounts.rs",
                include_str!("../../../engine/src/workload_accounts.rs"),
            ),
        ] {
            assert!(steps.iter().any(|step| matches!(
                step, Step::WriteFile { path, content, .. } if path == file && content == source
            )));
        }
        assert!(production.contains("prepare_owned_runtime(path, account, 0o700)"));
        assert!(production.contains("verify_owner_mode(path, account, mode)"));
        assert!(production.contains(&format!("const AUDIO_RUNTIME: &str = {AUDIO_RUNTIME:?};")));
        assert!(production.contains("verify_runtime_base(base, require_root_base)?;"));
        assert!(production.contains("prepare_owned_runtime(path, account, 0o755)"));
        assert!(production
            .contains("prepare_audio_runtime(audio_runtime, assignment.audio, require_char)?;"));
        assert!(production.contains("verify_owner_mode(audio_runtime, assignment.audio, 0o755)?;"));
    }

    /// td-seatd keeps off vgem's card and td-compositor's test mode names
    /// vgem's render node, each by the same name and the same two links: the
    /// device's own and its driver's. One rule in two crates, so a change to
    /// either spelling reds here.
    #[test]
    fn seatd_and_the_compositor_know_vgem_by_one_name() {
        const DMABUF: &str = include_str!("../../../td-compositor/src/dmabuf.rs");
        for source in [MAIN_RS, DMABUF] {
            assert_eq!(source.matches("const VGEM: &str = \"vgem\";").count(), 1);
        }
        assert!(MAIN_RS
            .contains("Ok(links_to(&device, VGEM)? || links_to(&device.join(\"driver\"), VGEM)?)"));
        assert!(MAIN_RS.contains("let device = class.join(card).join(\"device\");"));
        assert!(DMABUF.contains(
            "!links_to(&node.join(\"device\"), VGEM) && !links_to(&node.join(\"device/driver\"), VGEM)"
        ));
    }
}
