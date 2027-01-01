use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// Every source below is written out with a WriteFile, which the ladder
// `no_bootstrap_step_invokes_host_find_or_xargs` guard scans as a command
// surface. A `.rs` body is read only INSIDE its string literals, so an
// identifier like `Iterator::find` is free; what must not appear is a bare
// `find`/`xargs` in a LITERAL, which reads exactly as a command name would.
// That guard's roster exempts named reviewed bodies from even that, and none
// of td-compositor's is on it.
const MAIN_RS: &str = include_str!("../../../td-compositor/src/main.rs");
const RUNTIME_RS: &str = include_str!("../../../td-compositor/src/runtime.rs");
const MODULES: &[(&str, &str)] = &[
    (
        "secret_client",
        include_str!("../../../td-compositor/src/secret_client.rs"),
    ),
    (
        "secret_memory",
        include_str!("../../../td-secret/src/memory.rs"),
    ),
    (
        "app_policy",
        include_str!("../../../td-busd/src/app_policy.rs"),
    ),
    ("atlas", include_str!("../../../td-coverage/src/atlas.rs")),
    (
        "attention",
        include_str!("../../../td-compositor/src/attention.rs"),
    ),
    (
        "authority",
        include_str!("../../../td-compositor/src/authority.rs"),
    ),
    ("audio", include_str!("../../../td-compositor/src/audio.rs")),
    ("bar", include_str!("../../../td-compositor/src/bar.rs")),
    (
        "buffer",
        include_str!("../../../td-compositor/src/buffer.rs"),
    ),
    (
        "client",
        include_str!("../../../td-compositor/src/client.rs"),
    ),
    (
        "client_resources",
        include_str!("../../../td-compositor/src/client_resources.rs"),
    ),
    ("clock", include_str!("../../../td-compositor/src/clock.rs")),
    (
        "commit",
        include_str!("../../../td-compositor/src/commit.rs"),
    ),
    (
        "configure",
        include_str!("../../../td-compositor/src/configure.rs"),
    ),
    ("conn", include_str!("../../../td-compositor/src/conn.rs")),
    (
        "control",
        include_str!("../../../td-compositor/src/control.rs"),
    ),
    (
        "copier",
        include_str!("../../../td-compositor/src/copier.rs"),
    ),
    // The copy helper's request, one file with the helper's own.
    (
        "copy_wire",
        include_str!("../../../td-dmabuf-copy/src/wire.rs"),
    ),
    (
        "coverage",
        include_str!("../../../td-coverage/src/coverage.rs"),
    ),
    ("crc32", include_str!("../../../engine/src/crc32.rs")),
    ("sha256", include_str!("../../../engine/src/sha256.rs")),
    (
        "deflate",
        include_str!("../../../td-inflate/src/deflate.rs"),
    ),
    (
        "desktop",
        include_str!("../../../td-compositor/src/desktop.rs"),
    ),
    (
        "desktop_viewport",
        include_str!("../../../td-compositor/src/desktop_viewport.rs"),
    ),
    (
        "desktop_wire",
        include_str!("../../../td-desktop-protocol/src/wire.rs"),
    ),
    (
        "display",
        include_str!("../../../td-compositor/src/display.rs"),
    ),
    (
        "dmabuf",
        include_str!("../../../td-compositor/src/dmabuf.rs"),
    ),
    ("drm", include_str!("../../../td-compositor/src/drm.rs")),
    ("fence", include_str!("../../../td-compositor/src/fence.rs")),
    ("face", include_str!("../../../td-coverage/src/face.rs")),
    ("face_file", include_str!("../../../td-ui/src/face_file.rs")),
    (
        "font_search",
        include_str!("../../../td-widgets/src/font_search.rs"),
    ),
    ("filter", include_str!("../../../td-widgets/src/filter.rs")),
    ("font", include_str!("../../../td-widgets/src/font.rs")),
    (
        "font_data",
        include_str!("../../../td-widgets/src/font_data.rs"),
    ),
    ("gpu", include_str!("../../../td-compositor/src/gpu.rs")),
    (
        "frame_clock",
        include_str!("../../../td-compositor/src/frame_clock.rs"),
    ),
    (
        "framebuffer",
        include_str!("../../../td-compositor/src/framebuffer.rs"),
    ),
    ("gzip", include_str!("../../../td-inflate/src/gzip.rs")),
    ("allocation", include_str!("../../../td-alloc/src/lib.rs")),
    (
        "headless",
        include_str!("../../../td-compositor/src/headless.rs"),
    ),
    ("help", include_str!("../../../td-compositor/src/help.rs")),
    ("input", include_str!("../../../td-compositor/src/input.rs")),
    ("job_name", include_str!("../../../td-jobs/src/name.rs")),
    (
        "keyboard",
        include_str!("../../../td-compositor/src/keyboard.rs"),
    ),
    (
        "launcher",
        include_str!("../../../td-compositor/src/launcher.rs"),
    ),
    (
        "launcher_table",
        include_str!("../../../td-compositor/src/launcher_table.rs"),
    ),
    (
        "layout",
        include_str!("../../../td-compositor/src/layout.rs"),
    ),
    (
        "ledger",
        include_str!("../../../td-compositor/src/ledger.rs"),
    ),
    (
        "limits",
        include_str!("../../../td-compositor/src/limits.rs"),
    ),
    ("math", include_str!("../../../td-coverage/src/std_math.rs")),
    (
        "open_with",
        include_str!("../../../td-compositor/src/open_with.rs"),
    ),
    (
        "output",
        include_str!("../../../td-compositor/src/output.rs"),
    ),
    ("png_encode", include_str!("../../../td-png/src/encode.rs")),
    (
        "pointer",
        include_str!("../../../td-compositor/src/pointer.rs"),
    ),
    (
        "positioner",
        include_str!("../../../td-compositor/src/positioner.rs"),
    ),
    (
        "proc_status",
        include_str!("../../../td-ui/src/proc_status.rs"),
    ),
    (
        "quit_target",
        include_str!("../../../td-compositor/src/quit_target.rs"),
    ),
    (
        "entry_names",
        include_str!("../../../td-term/src/entry_names.rs"),
    ),
    ("link", include_str!("../../../td-mux-core/src/link.rs")),
    (
        "reportable",
        include_str!("../../../td-vt/src/reportable.rs"),
    ),
    ("runtime", RUNTIME_RS),
    (
        "desktop_prompt",
        include_str!("../../../td-compositor/src/desktop_prompt.rs"),
    ),
    (
        "desktop_tools",
        include_str!("../../../td-compositor/src/desktop_tools.rs"),
    ),
    ("scene", include_str!("../../../td-compositor/src/scene.rs")),
    (
        "screenshot",
        include_str!("../../../td-compositor/src/screenshot.rs"),
    ),
    (
        "seat_queue",
        include_str!("../../../td-compositor/src/seat_queue.rs"),
    ),
    (
        "server",
        include_str!("../../../td-compositor/src/server.rs"),
    ),
    (
        "session",
        include_str!("../../../td-compositor/src/session.rs"),
    ),
    ("psf2", include_str!("../../../td-font/src/psf2.rs")),
    ("sfnt", include_str!("../../../td-font/src/sfnt.rs")),
    ("style", include_str!("../../../td-font/src/style.rs")),
    (
        "socket",
        include_str!("../../../td-compositor/src/socket.rs"),
    ),
    ("sys", include_str!("../../../td-compositor/src/sys.rs")),
    ("device", include_str!("../../../td-fs/src/device.rs")),
    ("temp_dir", include_str!("../../../td-fs/src/temp_dir.rs")),
    ("text", include_str!("../../../td-compositor/src/text.rs")),
    (
        "gregorian",
        include_str!("../../../td-calendar/src/gregorian.rs"),
    ),
    ("timezone", include_str!("../../../td-civil/src/tzif.rs")),
    ("ui", include_str!("../../../td-compositor/src/ui.rs")),
    (
        "update_status",
        include_str!("../../../td-compositor/src/update_status.rs"),
    ),
    (
        "vm_bridge",
        include_str!("../../../td-compositor/src/vm_bridge.rs"),
    ),
    (
        "vm_wire",
        include_str!("../../../td-compositor/src/vm_wire.rs"),
    ),
    ("keymap", include_str!("../../../td-keyboard/keymap.rs")),
    ("wire", include_str!("../../../td-widgets/src/wire.rs")),
    (
        "workload_accounts",
        include_str!("../../../engine/src/workload_accounts.rs"),
    ),
];

/// Sibling sources staged beside the modules, at the paths the
/// `target-recipe` side of each `cfg_attr` mount names.
const STAGED_FILES: &[(&str, &str)] = &[
    (
        "td-agent-prompt/src/lib.rs",
        include_str!("../../../td-agent-prompt/src/lib.rs"),
    ),
    (
        "td-agent-prompt/src/approval.rs",
        include_str!("../../../td-agent-prompt/src/approval.rs"),
    ),
    (
        "td-agent-prompt/src/apps.rs",
        include_str!("../../../td-agent-prompt/src/apps.rs"),
    ),
    (
        "td-agent-prompt/src/caption.rs",
        include_str!("../../../td-agent-prompt/src/caption.rs"),
    ),
    (
        "td-agent-prompt/src/desktop.rs",
        include_str!("../../../td-agent-prompt/src/desktop.rs"),
    ),
    (
        "td-agent-prompt/src/paint.rs",
        include_str!("../../../td-agent-prompt/src/paint.rs"),
    ),
    (
        "td-agent-prompt/src/watch.rs",
        include_str!("../../../td-agent-prompt/src/watch.rs"),
    ),
    (
        "td-time/src/request.rs",
        include_str!("../../../td-time/src/request.rs"),
    ),
    (
        "td-calendar/src/gregorian.rs",
        include_str!("../../../td-calendar/src/gregorian.rs"),
    ),
    (
        "td-disks/src/setting.rs",
        include_str!("../../../td-disks/src/setting.rs"),
    ),
    (
        "td-authd/src/consent.rs",
        include_str!("../../../td-authd/src/consent.rs"),
    ),
    (
        "auth/channel.rs",
        include_str!("../../../td-authd/src/channel.rs"),
    ),
    ("auth/sys.rs", include_str!("../../../td-authd/src/sys.rs")),
    // The links link.rs's own tests run through.
    (
        "link_table.rs",
        include_str!("../../../td-mux-core/src/link_table.rs"),
    ),
    // sys.rs's safe SCM_RIGHTS child, one file with td-secret's (UNSAFE.md, td-compositor).
    (
        "secret/scm.rs",
        include_str!("../../../td-secret/src/scm.rs"),
    ),
    // `9a`'s admission: the primary name rule and the hostname rules.
    (
        "auth/primary_account.rs",
        include_str!("../../../td-authd/src/primary_account.rs"),
    ),
    (
        "auth/hostname.rs",
        include_str!("../../../td-firstboot/src/hostname.rs"),
    ),
    (
        "tests/channel.rs",
        include_str!("../../../td-authd/tests/channel.rs"),
    ),
    (
        "tests/sys.rs",
        include_str!("../../../td-authd/tests/sys.rs"),
    ),
    (
        "tests/fonts.rs",
        include_str!("../../../td-font/tests/fonts/mod.rs"),
    ),
];

/// td-pulse, which the volume keys and the bar's audio field are built on:
/// its root and its modules, staged at the crate's own path and compiled to
/// an rlib, as td-audio's recipe compiles it for the daemon. Listed here
/// rather than shared with that recipe because each recipe file names the
/// sources it reads.
const PULSE_LIB_RS: &str = include_str!("../../../td-pulse/src/lib.rs");
const PROTOCOL_RS: &str = include_str!("../../../td-pulse-protocol/src/lib.rs");
const PULSE: &[(&str, &str)] = &[
    ("td-pulse-protocol/src/lib.rs", PROTOCOL_RS),
    ("td-pulse/src/lib.rs", PULSE_LIB_RS),
    (
        "td-pulse-protocol/src/apps.rs",
        include_str!("../../../td-pulse-protocol/src/apps.rs"),
    ),
    (
        "td-pulse-protocol/src/client.rs",
        include_str!("../../../td-pulse-protocol/src/client.rs"),
    ),
    (
        "td-pulse-protocol/src/proto.rs",
        include_str!("../../../td-pulse-protocol/src/proto.rs"),
    ),
    (
        "td-pulse/src/socket.rs",
        include_str!("../../../td-pulse/src/socket.rs"),
    ),
    (
        "td-pulse-protocol/src/tag.rs",
        include_str!("../../../td-pulse-protocol/src/tag.rs"),
    ),
    (
        "td-pulse-protocol/src/wire.rs",
        include_str!("../../../td-pulse-protocol/src/wire.rs"),
    ),
];

const GPU: &[(&str, &str)] = &[
    (
        "td-gpu/src/client.rs",
        include_str!("../../../td-gpu/src/client.rs"),
    ),
    (
        "td-gpu-linux/src/desktop.rs",
        include_str!("../../../td-gpu-linux/src/desktop.rs"),
    ),
    (
        "td-gpu/src/batch.rs",
        include_str!("../../../td-gpu/src/batch.rs"),
    ),
    (
        "td-gpu/src/scene.rs",
        include_str!("../../../td-gpu/src/scene.rs"),
    ),
    (
        "td-gpu/src/frames.rs",
        include_str!("../../../td-gpu/src/frames.rs"),
    ),
    (
        "td-gpu/src/lib.rs",
        include_str!("../../../td-gpu/src/lib.rs"),
    ),
    (
        "td-gpu/src/wave32.rs",
        include_str!("../../../td-gpu/src/wave32.rs"),
    ),
    (
        "td-gpu-linux/src/lib.rs",
        include_str!("../../../td-gpu-linux/src/lib.rs"),
    ),
    (
        "td-gpu-linux/src/main.rs",
        include_str!("../../../td-gpu-linux/src/main.rs"),
    ),
    (
        "td-gpu-linux/src/mixed.rs",
        include_str!("../../../td-gpu-linux/src/mixed.rs"),
    ),
    (
        "td-gpu-linux/src/render.rs",
        include_str!("../../../td-gpu-linux/src/render.rs"),
    ),
    (
        "td-gpu-linux/src/sys.rs",
        include_str!("../../../td-gpu-linux/src/sys.rs"),
    ),
];

/// td-dmabuf-copy, the copy helper the compositor spawns from its own
/// directory for CPU composition of client dmabufs: staged at the crate's
/// own path and built beside the compositor as `bin/td-dmabuf-copy`.
const DMABUF_COPY_MAIN: &str = "td-dmabuf-copy/src/main.rs";
const DMABUF_COPY: &[(&str, &str)] = &[
    (
        DMABUF_COPY_MAIN,
        include_str!("../../../td-dmabuf-copy/src/main.rs"),
    ),
    (
        "td-dmabuf-copy/src/filter.rs",
        include_str!("../../../td-dmabuf-copy/src/filter.rs"),
    ),
    (
        "td-dmabuf-copy/src/sys.rs",
        include_str!("../../../td-dmabuf-copy/src/sys.rs"),
    ),
    (
        "td-dmabuf-copy/src/wire.rs",
        include_str!("../../../td-dmabuf-copy/src/wire.rs"),
    ),
];

/// td-std, the heap facade the mounted DEFLATE and PNG encoders, td-font's
/// sfnt reader, td-coverage's rasterizer, atlas and face, the wire codec and the Unifont reader (and,
/// in the session tests, td-inflate's gzip.rs) name their types through:
/// compiled to an rlib both builds link, as td-pulse's is.
const STD: &[(&str, &str)] = &[(
    "td-std/src/lib.rs",
    include_str!("../../../td-std/src/lib.rs"),
)];

#[cfg(test)]
fn declared_modules() -> Vec<&'static str> {
    let mut names = Vec::new();
    for line in MAIN_RS.lines().chain(RUNTIME_RS.lines()) {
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

    let mut steps = vec![
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::WriteFile {
            path: "{src}/main.rs".into(),
            content: MAIN_RS.into(),
            exec: false,
        },
    ];
    for (name, source) in MODULES {
        steps.push(Step::WriteFile {
            path: format!("{{src}}/{name}.rs"),
            content: (*source).into(),
            exec: false,
        });
    }
    for directory in [
        "{src}/auth",
        "{src}/td-agent-prompt/src",
        "{src}/tests",
        "{src}/td-authd/src",
        "{src}/td-time/src",
        "{src}/td-calendar/src",
        "{src}/td-disks/src",
        "{src}/td-pulse/src",
        "{src}/td-pulse-protocol/src",
        "{src}/td-std/src",
        "{src}/td-dmabuf-copy/src",
        "{src}/td-gpu/src",
        "{src}/td-gpu-linux/src",
    ] {
        steps.push(Step::MkDir {
            path: directory.into(),
        });
    }
    for (name, source) in STAGED_FILES
        .iter()
        .chain(PULSE)
        .chain(STD)
        .chain(DMABUF_COPY)
        .chain(GPU)
    {
        steps.push(Step::WriteFile {
            path: format!("{{src}}/{name}"),
            content: (*source).into(),
            exec: false,
        });
    }
    steps.extend([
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
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_agent_prompt",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_agent_prompt.rlib",
                "{src}/td-agent-prompt/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        // Like td-backlight, without panic=abort: the session tests link it
        // with the test harness's unwinding.
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_std",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_std.rlib",
                "{src}/td-std/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_std={src}/libtd_std.rlib",
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_pulse_protocol",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_pulse_protocol.rlib",
                "{src}/td-pulse-protocol/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_pulse_protocol={src}/libtd_pulse_protocol.rlib",
                "-L",
                "dependency={src}",
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_pulse",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_pulse.rlib",
                "{src}/td-pulse/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_gpu",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_gpu.rlib",
                "{src}/td-gpu/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_gpu={src}/libtd_gpu.rlib",
                "--extern",
                "td_backlight={src}/libtd_backlight.rlib",
                "--extern",
                "td_agent_prompt={src}/libtd_agent_prompt.rlib",
                "--extern",
                "td_pulse={src}/libtd_pulse.rlib",
                "-L",
                "dependency={src}",
                "--extern",
                "td_std={src}/libtd_std.rlib",
                "--edition",
                "2021",
                "--cfg",
                "feature=\"target-recipe\"",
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
                "{out}/bin/td-compositor",
                "{src}/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_gpu_linux",
                "--extern",
                "td_gpu={src}/libtd_gpu.rlib",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "opt-level=s",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{src}/libtd_gpu_linux.rlib",
                "{src}/td-gpu-linux/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-name",
                "td_gpu_selftest",
                "--extern",
                "td_gpu_linux={src}/libtd_gpu_linux.rlib",
                "-L",
                "dependency={src}",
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
                "{out}/bin/td-gpu-selftest",
                "{src}/td-gpu-linux/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        // The copy helper, beside the compositor that spawns it from its own
        // directory (td-dmabuf-copy/DESIGN.md, "How it runs").
        target_rustc(
            "{src}",
            rustc,
            &[
                "--edition",
                "2021",
                "--crate-name",
                "td_dmabuf_copy",
                "--extern",
                "td_gpu_linux={src}/libtd_gpu_linux.rlib",
                "-L",
                "dependency={src}",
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
                "{out}/bin/td-dmabuf-copy",
                "{src}/td-dmabuf-copy/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        Step::Symlink {
            target: "td-compositor".into(),
            link: "{out}/bin/td-ui-demo".into(),
        },
        // And the control client under a third. It shares the artifact for a
        // reason of its own: the request vocabulary and the compositor that
        // answers it are one module, so two binaries built from one source
        // cannot drift apart on the wire.
        Step::Symlink {
            target: "td-compositor".into(),
            link: "{out}/bin/td-ctl".into(),
        },
        Step::Require {
            paths: vec![
                "{out}/bin/td-compositor".into(),
                "{out}/bin/td-ui-demo".into(),
                "{out}/bin/td-ctl".into(),
                "{out}/bin/td-dmabuf-copy".into(),
                "{out}/bin/td-gpu-selftest".into(),
            ],
            exec: true,
        },
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_backlight={src}/libtd_backlight.rlib",
                "--extern",
                "td_agent_prompt={src}/libtd_agent_prompt.rlib",
                "--extern",
                "td_pulse={src}/libtd_pulse.rlib",
                "--extern",
                "td_gpu={src}/libtd_gpu.rlib",
                "-L",
                "dependency={src}",
                "--extern",
                "td_std={src}/libtd_std.rlib",
                "--edition",
                "2021",
                "--test",
                "--crate-name",
                "td_compositor_session_tests",
                "--cfg",
                "feature=\"target-recipe\"",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "relocation-model=static",
                "-o",
                "{root}/session-tests",
                "{src}/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        Step::run("{root}", &["{root}/session-tests", "authority::"]),
        Step::run("{root}", &["{root}/session-tests", "secret_client::"])
            .env("RUST_TEST_NOCAPTURE", "1"),
        Step::run("{root}", &["{root}/session-tests", "physical_attention_"]),
        Step::run("{root}", &["{root}/session-tests", "timezone::"]),
        Step::run("{root}", &["{root}/session-tests", "clock::"]),
        Step::run("{root}", &["{root}/session-tests", "bar::"]),
        Step::run("{root}", &["{root}/session-tests", "update_status::"]),
        Step::run("{root}", &["{root}/session-tests", "gpu::"]),
        Step::run("{root}", &["{root}/session-tests", "audio::"]),
        split_target_debug("{out}"),
        Step::assert_static(&[
            "{out}/bin/td-compositor",
            "{out}/bin/td-ui-demo",
            "{out}/bin/td-ctl",
            "{out}/bin/td-dmabuf-copy",
            "{out}/bin/td-gpu-selftest",
        ]),
    ]);

    Recipe::mesboot("td-compositor", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::super::system_x86_64::ROOTCHECK_ETC_NAME;
    use super::*;
    use crate::shared::{
        TD_APPLICATION_CONFIG_PATH, TD_APPLICATION_LAUNCHER_TABLE, TD_APPLICATION_REGISTRY,
        TD_JAIL_FIXTURE_ALIAS, TD_JAIL_FIXTURE_DOWNLOAD_TARGET, TD_JAIL_FIXTURE_ENTRY,
        TD_JAIL_FIXTURE_GRANT_FILE, TD_JAIL_FIXTURE_GRANT_ROOT, TD_JAIL_FIXTURE_PICTURES_TARGET,
        TD_POINTER_ABSOLUTE_MARKER, TD_UI_CLIENT_RUNTIME_MARKER, TD_WAYLAND_RUNTIME_MARKER,
    };
    use crate::shared::{TD_COMPOSITOR_FLIP_MARKER, TD_COMPOSITOR_KMS_MARKER};

    #[test]
    fn embedded_rust_does_not_contain_live_recipe_templates() {
        for (name, source) in std::iter::once(("main", MAIN_RS))
            .chain(MODULES.iter().copied())
            .chain(GPU.iter().copied())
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
    #[allow(clippy::unwrap_used, clippy::indexing_slicing)]
    fn authority_producer_stages_shared_sources_and_executes_target_tests() {
        let authority = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "authority").then_some(*source))
            .unwrap();
        for path in [
            "auth/channel.rs",
            "auth/sys.rs",
            "td-authd/src/consent.rs",
            "auth/primary_account.rs",
            "auth/hostname.rs",
        ] {
            assert!(authority.contains(&format!("path = {path:?}")));
        }
        let recipe = recipe();
        for (path, expected) in [
            (
                "{src}/td-authd/src/consent.rs",
                include_str!("../../../td-authd/src/consent.rs"),
            ),
            (
                "{src}/auth/channel.rs",
                include_str!("../../../td-authd/src/channel.rs"),
            ),
            (
                "{src}/auth/sys.rs",
                include_str!("../../../td-authd/src/sys.rs"),
            ),
            (
                "{src}/auth/primary_account.rs",
                include_str!("../../../td-authd/src/primary_account.rs"),
            ),
            (
                "{src}/auth/hostname.rs",
                include_str!("../../../td-firstboot/src/hostname.rs"),
            ),
            (
                "{src}/tests/channel.rs",
                include_str!("../../../td-authd/tests/channel.rs"),
            ),
            (
                "{src}/tests/sys.rs",
                include_str!("../../../td-authd/tests/sys.rs"),
            ),
        ] {
            let writes: Vec<_> = recipe
                .steps
                .iter()
                .flatten()
                .filter_map(|step| match step {
                    Step::WriteFile {
                        path: actual,
                        content,
                        exec,
                    } if actual == path => {
                        assert!(!exec);
                        Some(content.as_str())
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(writes, [expected]);
        }
        let runs: Vec<_> = recipe
            .steps
            .iter()
            .flatten()
            .filter_map(|step| match step {
                Step::Run { argv, .. } => Some(argv),
                _ => None,
            })
            .collect();
        let compile = runs
            .iter()
            .position(|argv| argv.iter().any(|arg| arg == "td_compositor_session_tests"))
            .unwrap();
        let execute = runs
            .iter()
            .position(|argv| argv.as_slice() == ["{root}/session-tests", "authority::"])
            .unwrap();
        assert!(compile < execute);
        for filter in [
            "secret_client::",
            "physical_attention_",
            "timezone::",
            "clock::",
            "bar::",
            "update_status::",
            "gpu::",
        ] {
            assert!(runs
                .iter()
                .any(|argv| argv.as_slice() == ["{root}/session-tests", filter]));
        }
        let args = runs[compile];
        assert!(args.iter().any(|arg| arg == "--test"));
        assert!(args.iter().any(|arg| arg == "{src}/main.rs"));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--cfg", "feature=\"target-recipe\""]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["--target", "x86_64-unknown-linux-gnu"]));
        assert!(args
            .windows(2)
            .any(|pair| pair == ["-o", "{root}/session-tests"]));
    }

    #[test]
    fn both_compositor_builds_link_the_prompt_library() {
        let steps = recipe().steps.unwrap_or_default();
        let library = include_str!("../../../td-agent-prompt/src/lib.rs");
        for module in library
            .lines()
            .filter_map(|line| line.strip_prefix("mod ")?.strip_suffix(';'))
        {
            let staged = format!("{{src}}/td-agent-prompt/src/{module}.rs");
            assert!(
                steps.iter().any(|step| matches!(step,
                    Step::WriteFile { path, .. } if path == &staged
                )),
                "missing {staged}"
            );
        }
        let mut linked = Vec::new();
        for step in steps {
            if let Step::Run { argv, .. } = step {
                if argv
                    .windows(2)
                    .any(|a| a == ["--extern", "td_agent_prompt={src}/libtd_agent_prompt.rlib"])
                {
                    linked.push(argv);
                }
            }
        }
        assert_eq!(linked.len(), 2);
        for name in ["{out}/bin/td-compositor", "td_compositor_session_tests"] {
            assert!(linked.iter().any(|args| args.iter().any(|arg| arg == name)));
        }
    }

    /// The mounted encoders, td-font's sfnt.rs, td-coverage's coverage.rs, atlas.rs, face.rs,
    /// and gzip.rs in the session
    /// tests, name
    /// td-std: both builds link its rlib, and what is staged is td-std's
    /// file.
    #[test]
    fn recipe_links_td_std_into_both_builds() {
        let steps = recipe().steps.unwrap_or_default();
        let facade = ["--extern", "td_std={src}/libtd_std.rlib"];
        let linked: Vec<_> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Run { argv, .. } => Some(argv),
                _ => None,
            })
            .filter(|argv| argv.windows(2).any(|pair| pair == facade))
            .collect();
        assert_eq!(linked.len(), 3, "protocol, binary and session tests");
        assert!(linked
            .iter()
            .any(|args| args.iter().any(|arg| arg == "td_pulse_protocol")));
        assert!(linked
            .iter()
            .any(|argv| argv.iter().any(|arg| arg == "{out}/bin/td-compositor")));
        assert!(linked
            .iter()
            .any(|argv| argv.iter().any(|arg| arg == "td_compositor_session_tests")));
        let source = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../td-std/src/lib.rs");
        let on_disk = std::fs::read_to_string(source).unwrap();
        assert_eq!(STD, [("td-std/src/lib.rs", on_disk.as_str())]);
    }

    /// A `#[path]` the flat layout cannot follow fails only in the target
    /// build, since the host resolves it in the repository. So every path
    /// mount in a staged source is a `cfg_attr` pair: the host side, or a
    /// `target-recipe` side naming a file this recipe writes; or it is bare
    /// and names a staged file beside its own, which is beside it in both
    /// layouts. main.rs alone may mount host-only, since a top-level module's
    /// default path is the flat file MODULES writes; a nested module's default
    /// is a directory the recipe never makes.
    #[test]
    fn every_staged_path_mount_names_a_staged_file() {
        let staged: Vec<String> = MODULES
            .iter()
            .map(|(name, _)| format!("{name}.rs"))
            .chain(STAGED_FILES.iter().map(|(name, _)| (*name).to_string()))
            .collect();
        let sources = std::iter::once(("main", MAIN_RS)).chain(MODULES.iter().copied());
        for (name, source) in sources {
            let squeezed: String = source.chars().filter(|c| !c.is_whitespace()).collect();
            for (at, bare) in squeezed.match_indices("#[path=\"") {
                let path = squeezed[at + bare.len()..].split('"').next().unwrap();
                assert!(
                    !path.contains('/') && staged.iter().any(|file| file == path),
                    "{name} mounts {path} bare"
                );
            }
            const HOST: &str = "#[cfg_attr(not(feature=\"target-recipe\")";
            const TARGET: &str = "#[cfg_attr(feature=\"target-recipe\"";
            // Where the last host-side mount ended: its target side must
            // start exactly there, on the same `mod`.
            let mut host_end = None;
            for (at, _) in squeezed.match_indices("#[cfg_attr(") {
                let attribute = &squeezed[at..];
                let attribute = &attribute[..attribute.find(")]").expect("closed cfg_attr")];
                let Some((_, path)) = attribute.split_once("path=\"") else {
                    continue;
                };
                let path = path.split('"').next().expect("quoted path");
                let end = at + attribute.len() + 2;
                if attribute.starts_with(HOST) {
                    assert!(
                        name == "main" || squeezed[end..].starts_with(TARGET),
                        "{name} has a host-only path mount"
                    );
                    host_end = Some(end);
                    continue;
                }
                assert!(attribute.starts_with(TARGET), "{name}: {attribute}");
                assert_eq!(
                    host_end,
                    Some(at),
                    "{name} mounts {path} without its host side"
                );
                assert!(
                    staged.iter().any(|file| file == path),
                    "{name} mounts {path}, which the recipe does not stage"
                );
            }
        }
    }

    #[test]
    #[allow(clippy::unwrap_used)]
    fn gpu_probe_is_a_separate_static_program() {
        let steps = recipe().steps.unwrap_or_default();
        let library = steps
            .iter()
            .position(|step| {
                matches!(step, Step::Run{argv,..}
            if argv.iter().any(|arg|arg=="{src}/td-gpu/src/lib.rs")
            && !argv.iter().any(|arg|arg=="panic=abort"))
            })
            .unwrap();
        let mut linked = 0;
        for (index, step) in steps.iter().enumerate() {
            if let Step::Run { argv, .. } = step {
                if argv.iter().any(|arg| arg == "{src}/main.rs") {
                    let gpu = argv
                        .windows(2)
                        .any(|pair| pair == ["--extern", "td_gpu={src}/libtd_gpu.rlib"]);
                    assert!(gpu);
                    if gpu {
                        assert!(index > library);
                        linked += 1;
                    }
                }
            }
        }
        assert_eq!(linked, 2);
        let path = "{out}/bin/td-gpu-selftest";
        for (name, body) in GPU {
            if name.ends_with("/main.rs") || name.ends_with("/lib.rs") {
                for module in body.lines().filter_map(|line| {
                    line.strip_prefix("pub ")
                        .unwrap_or(line)
                        .strip_prefix("mod ")?
                        .strip_suffix(';')
                }) {
                    if !matches!(module, "checks" | "tests" | "model") {
                        let (directory, _) = name.rsplit_once('/').unwrap();
                        let file = format!("{directory}/{module}.rs");
                        assert!(GPU.iter().any(|(path, _)| *path == file));
                    }
                }
            }
        }
        let split = steps
            .iter()
            .position(|step| matches!(step,Step::SplitDebugTree{root,..} if root=="{out}"))
            .unwrap();
        assert!(steps
            .iter()
            .take(split)
            .any(|step| matches!(step,Step::Run{argv,..}
            if argv.iter().any(|arg|arg==path)
            && argv.windows(2).any(|pair|pair==["-C","target-feature=+crt-static"])
            && argv.windows(2).any(|pair|pair==["-C","panic=abort"]))));
        for (file, body) in GPU {
            let staged = format!("{{src}}/{file}");
            assert!(steps
                .iter()
                .any(|step| matches!(step, Step::WriteFile { path, content, .. }
                    if path == &staged && content == body)));
        }
        assert!(steps.iter().any(
            |step| matches!(step,Step::Run{argv,..} if argv.iter().any(|arg|arg==path)
            && argv.iter().any(|arg|arg=="td_gpu_linux={src}/libtd_gpu_linux.rlib")
            && argv.iter().any(|arg|arg=="{src}/td-gpu-linux/src/main.rs"))
        ));
        assert!(steps.iter().skip(library + 1).any(
            |step| matches!(step,Step::Run{argv,..} if argv.iter().any(|arg|arg=="{src}/libtd_gpu_linux.rlib")
            && argv.iter().any(|arg|arg=="td_gpu={src}/libtd_gpu.rlib")
            && argv.iter().any(|arg|arg=="{src}/td-gpu-linux/src/lib.rs"))
        ));
        assert!(steps.iter().any(
            |step| matches!(step,Step::Require{paths,exec:true} if paths.iter().any(|p|p==path))
        ));
        assert!(steps
            .iter()
            .any(|step| matches!(step,Step::AssertStatic{paths} if paths.iter().any(|p|p==path))));
    }

    /// The copy helper is staged whole — its root and every module it
    /// declares, as the files on disk — built static with panic=abort into
    /// the compositor's own bin, required and asserted static, before the
    /// debug split; the compositor mounts the helper's own request file.
    #[test]
    #[allow(clippy::unwrap_used)]
    fn recipe_builds_the_copy_helper_beside_the_compositor() {
        let main = DMABUF_COPY
            .iter()
            .find_map(|(path, source)| (*path == DMABUF_COPY_MAIN).then_some(*source))
            .unwrap();
        let mut declared: Vec<String> = main
            .lines()
            .filter_map(|line| line.trim().strip_prefix("mod ")?.strip_suffix(';'))
            .map(|name| format!("td-dmabuf-copy/src/{name}.rs"))
            .chain(std::iter::once(DMABUF_COPY_MAIN.to_string()))
            .collect();
        let mut staged: Vec<String> = DMABUF_COPY
            .iter()
            .map(|(path, _)| (*path).to_string())
            .collect();
        declared.sort_unstable();
        staged.sort_unstable();
        assert_eq!(staged, declared);
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (path, source) in DMABUF_COPY {
            assert_eq!(
                std::fs::read_to_string(root.join(path)).unwrap(),
                *source,
                "{path}"
            );
        }
        let wire = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "copy_wire").then_some(*source))
            .unwrap();
        assert_eq!(
            wire,
            std::fs::read_to_string(root.join("td-dmabuf-copy/src/wire.rs")).unwrap()
        );
        let steps = recipe().steps.unwrap_or_default();
        let build = steps
            .iter()
            .position(|step| match step {
                Step::Run { argv, .. } => argv.iter().any(|arg| arg == "{out}/bin/td-dmabuf-copy"),
                _ => false,
            })
            .unwrap();
        let Step::Run { argv, .. } = &steps[build] else {
            unreachable!()
        };
        assert!(argv
            .iter()
            .any(|arg| arg == "{src}/td-dmabuf-copy/src/main.rs"));
        for pair in [
            ["--extern", "td_gpu_linux={src}/libtd_gpu_linux.rlib"],
            ["-L", "dependency={src}"],
            ["-C", "panic=abort"],
            ["-C", "target-feature=+crt-static"],
            ["--target", "x86_64-unknown-linux-gnu"],
        ] {
            assert!(argv.windows(2).any(|window| window == pair), "{pair:?}");
        }
        let required = steps
            .iter()
            .position(|step| {
                matches!(step, Step::Require { paths, .. }
                    if paths.iter().any(|path| path == "{out}/bin/td-dmabuf-copy"))
            })
            .unwrap();
        assert!(build < required);
        let split = steps
            .iter()
            .position(|step| matches!(step, Step::SplitDebugTree { root, .. } if root == "{out}"))
            .unwrap();
        assert!(build < split);
        assert!(steps.iter().skip(split).any(|step| matches!(
            step,
            Step::AssertStatic { paths } if paths.iter().any(|path| path == "{out}/bin/td-dmabuf-copy")
        )));
    }

    /// td-pulse is staged whole: every module its root declares, and the
    /// rlib both compositor builds link.
    #[test]
    fn recipe_stages_td_pulse_whole() {
        for (root, prefix) in [
            (PULSE_LIB_RS, "td-pulse/src/"),
            (PROTOCOL_RS, "td-pulse-protocol/src/"),
        ] {
            let mut declared: Vec<&str> = root
                .lines()
                .filter_map(|line| line.trim().strip_prefix("pub mod ")?.strip_suffix(';'))
                .chain(std::iter::once("lib"))
                .collect();
            let mut staged: Vec<&str> = PULSE
                .iter()
                .filter_map(|(path, _)| path.strip_prefix(prefix)?.strip_suffix(".rs"))
                .collect();
            declared.sort_unstable();
            staged.sort_unstable();
            assert_eq!(staged, declared);
        }
        let steps = recipe().steps.unwrap_or_default();
        let linked = steps
            .iter()
            .filter(|step| match step {
                Step::Run { argv, .. } => argv
                    .iter()
                    .any(|arg| arg == "td_pulse={src}/libtd_pulse.rlib"),
                _ => false,
            })
            .count();
        assert_eq!(linked, 2, "the binary and the session tests");
        // The volume keys dial the socket the audio unit serves.
        let audio = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "audio").then_some(*source))
            .unwrap();
        let socket = td_engine::permissions::TD_AUDIO_SOCKET_PATH;
        assert!(audio.contains(&format!("pub const SOCKET: &str = \"{socket}\";")));
    }

    #[test]
    fn recipe_writes_every_declared_module() {
        let mut declared = declared_modules();
        let mut written: Vec<&str> = MODULES.iter().map(|(name, _)| *name).collect();
        declared.sort_unstable();
        written.sort_unstable();
        assert_eq!(declared, written);
        assert!(MAIN_RS.contains("#![deny(unsafe_code)]"));
        let client = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "client").then_some(*source))
            .expect("client source");
        let fixture_boundary = client
            .split_once("fn verify_jail_boundary")
            .expect("jail fixture boundary")
            .1
            .split_once("fn verify_jail_mounts")
            .expect("jail fixture mount boundary")
            .0;
        let fixture_mounts = client
            .split_once("fn verify_jail_mounts")
            .expect("jail fixture mounts")
            .1
            .split_once("fn verify_jail_loopback")
            .expect("jail fixture network boundary")
            .0;
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_ID: &str = \"{TD_JAIL_FIXTURE_ALIAS}\";"
        )));
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_ENTRY: &str = \"{TD_JAIL_FIXTURE_ENTRY}\";"
        )));
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_GRANT_FILE: &str = \"{TD_JAIL_FIXTURE_GRANT_FILE}\";"
        )));
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_DOWNLOAD_TARGET: &str = \"{TD_JAIL_FIXTURE_DOWNLOAD_TARGET}\";"
        )));
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_PICTURES_TARGET: &str = \"{TD_JAIL_FIXTURE_PICTURES_TARGET}\";"
        )));
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_GRANT_ROOT: &str = \"{TD_JAIL_FIXTURE_GRANT_ROOT}\";"
        )));
        assert!(client.contains(&format!(
            "pub(crate) const JAIL_FIXTURE_UID: u32 = {};",
            td_engine::application_spec::APPLICATION_UID
        )));
        for authority in [
            TD_APPLICATION_CONFIG_PATH,
            TD_APPLICATION_REGISTRY,
            TD_APPLICATION_LAUNCHER_TABLE,
        ] {
            assert!(
                fixture_boundary.contains(&format!("        \"{authority}\",")),
                "fixture source lacks authority sentinel {authority}"
            );
        }
        assert!(
            fixture_boundary.contains(&format!("        \"/etc/{ROOTCHECK_ETC_NAME}\",")),
            "fixture source lacks image sentinel /etc/{ROOTCHECK_ETC_NAME}"
        );
        assert!(fixture_mounts.contains("(\"/etc\", \"configuration\")"));
        assert!(fixture_mounts.contains("for immutable_root in [\"/app\", \"/usr\", \"/etc\"]"));
        for row in [
            "const JAIL_FIXTURE_STATUS_EXIT_CODE: i32 = 70;",
            "const JAIL_FIXTURE_BOUNDARY_EXIT_CODE: i32 = 71;",
            "const JAIL_FIXTURE_MOUNTS_EXIT_CODE: i32 = 72;",
            "const JAIL_FIXTURE_LOOPBACK_EXIT_CODE: i32 = 73;",
            "const JAIL_FIXTURE_FILESYSTEM_EXIT_CODE: i32 = 74;",
        ] {
            assert!(client.contains(row), "fixture source lacks {row}");
        }
        assert!(client.contains("fs::File::open(\"/proc/1/fd/1\")"));
        assert!(MAIN_RS.contains("executable == client::JAIL_FIXTURE_ENTRY"));
        assert!(MAIN_RS.contains("Some(client::JAIL_FIXTURE_ID.as_ref())"));
        assert!(MAIN_RS.contains("process::exit(error.exit_code())"));
        let launcher = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "launcher").then_some(*source))
            .expect("launcher source");
        // The development launcher names its own client; the authority's
        // card takes applications from the image's launcher table, whose
        // reader keeps only names root's requests can carry.
        assert!(launcher.contains("pub client: PathBuf"));
        assert!(
            launcher.contains("return Err(\"applications require the paired authority\".into());")
        );
        let table = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "launcher_table").then_some(*source))
            .expect("launcher table source");
        assert!(table.contains("pub(crate) const PATH: &str = \"/etc/td-launcher.tsv\";"));
        assert!(table.contains(&format!(
            "pub(crate) const MAX_ROWS: usize = {};",
            td_engine::launcher::MAX_APPLICATIONS
        )));
        // The reader's bounds are the table compiler's, so no table the
        // builder writes is one the card refuses.
        assert!(table.contains("const MAX_BYTES: usize = 1024 * 1024;"));
        assert_eq!(
            td_engine::launcher::MAX_APPLICATION_TABLE_BYTES,
            1024 * 1024
        );
        for (name, bound) in [
            (
                "MAX_DISPLAY_BYTES",
                td_engine::launcher::MAX_DISPLAY_NAME_BYTES,
            ),
            ("MAX_TERMS", td_engine::launcher::MAX_SEARCH_TERMS),
            ("MAX_TERM_BYTES", td_engine::launcher::MAX_SEARCH_TERM_BYTES),
            ("MAX_APP_ID_BYTES", td_engine::launcher::MAX_APP_ID_BYTES),
        ] {
            assert!(
                table.contains(&format!("const {name}: usize = {bound};")),
                "{name}"
            );
        }
        assert!(table.contains(
            "rows.retain(|row| crate::authority::consent::application_name(&row.name));"
        ));
        let input = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "input").then_some(*source))
            .expect("input source");
        assert!(input.contains(
            "if let LaunchRequest::Application(index) | LaunchRequest::Install(index) = request {"
        ));
        assert!(input.contains("runtime.activate_application(&name)?"));
        let server = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "server").then_some(*source))
            .expect("server source");
        // The pin is on the EMIT, not on a string beside it: a helper that
        // returns the right bytes proves nothing about what reaches stdout.
        assert!(server.contains(&format!(
            "writeln!(out, \"{TD_WAYLAND_RUNTIME_MARKER} socket={{}}\", path.display())"
        )));
        let client = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "client").then_some(*source))
            .expect("client source");
        assert!(client.contains("if is_jail_fixture()"));
        assert!(client.contains("verify_jail_fixture(true, true)?"));
        assert!(client.contains("verify_jail_fixture(!shared_network, false)?"));
        assert!(client.contains(&format!(
            "writeln!(out, \"{TD_UI_CLIENT_RUNTIME_MARKER} surface={{}}x{{}}\", width, height)"
        )));
        // The absolute-pointer marker is the only evidence that a real device
        // answered `EVIOCGABS`, and the whole CALL is pinned as the three
        // above are — a literal alone would be satisfied by a `const` nothing
        // prints. Every argument is in it because their order is the part no
        // runtime check on this gate can see: `minimum` and `maximum` are two
        // fields of one type, so a crossed pair prints a reversed range that
        // latches exactly the same.
        let input = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "input").then_some(*source))
            .expect("input source");
        let emit = [
            "        eprintln!(".to_string(),
            format!(
                "            \"{TD_POINTER_ABSOLUTE_MARKER} device={{}} \
                 x={{}}..{{}} y={{}}..{{}}\","
            ),
            "            path.display(),".to_string(),
            "            axes.x.minimum,".to_string(),
            "            axes.x.maximum,".to_string(),
            "            axes.y.minimum,".to_string(),
            "            axes.y.maximum".to_string(),
            "        );".to_string(),
        ]
        .join("\n");
        assert!(input.contains(&emit), "input.rs no longer emits the marker");
    }

    /// The ladder's markers and the strings the compositor actually prints are
    /// two copies of one fact in two crates that cannot import each other, so
    /// the only thing that can hold them together is a test that reads both.
    ///
    /// The boot check greps for each marker at the START of a line and then
    /// believes the fields after it. A compositor that printed a different
    /// string would fail the boot with "the marker was absent", which reads as
    /// a broken card rather than as a renamed constant.
    #[test]
    fn the_kms_boot_markers_are_the_ones_the_compositor_prints() {
        assert!(
            MAIN_RS.contains(&format!(
                "\"\\n{TD_COMPOSITOR_KMS_MARKER} {{lit}} output={{}}x{{}} stride={{}}\\n\""
            )),
            "td-compositor no longer prints {TD_COMPOSITOR_KMS_MARKER} in the shape the boot \
             check reads"
        );
        assert!(
            MAIN_RS.contains(&format!(
                "\"\\n{TD_COMPOSITOR_FLIP_MARKER} cookie={{:#x}} flip=ok\\n\""
            )),
            "td-compositor no longer prints {TD_COMPOSITOR_FLIP_MARKER} in the shape the boot \
             check reads"
        );
        // The FIELDS inside `{lit}` are a second copy of the same fact:
        // discovery's and the swap chain's describe them and `native_boot.rs`
        // reads them with `strip_prefix`. A rename passes every host test in
        // both crates and then fails every agent's `native-boot-system` with a
        // report the check reads as a broken card.
        let drm = MODULES
            .iter()
            .find(|(name, _)| *name == "drm")
            .map(|(_, source)| *source)
            .expect("td-compositor no longer declares a drm module");
        assert!(
            drm.contains(r#""driver={} connector={}#{} status={} crtc={} "#),
            "discovery no longer describes the fields the boot check reads"
        );
        assert!(
            drm.contains(
                r#""{} fb={},{} modeset=ok atomic=1 primary={} cursor={cursor} cursor-plane={} overlay-test={overlay}""#
            ),
            "open_kms no longer describes the swap chain and its cursor plane the way the \
             boot check reads them"
        );
    }
}
