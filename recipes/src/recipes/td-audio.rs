use crate::shared::{split_target_debug, target_rustc};
use crate::types::{Recipe, Step};

// td-audio is compiled directly with the source-built target rustc and no
// third-party crates. It is static for the same reason td-profiler is: a daemon
// that owns the only path to the hardware must not depend on a dynamic loader
// that the thing it is diagnosing may have broken. The crate is the one source
// of truth; this recipe preserves the source layout, including the shared
// broker policy, for direct rustc module resolution, and first compiles the
// td-pulse protocol codec to the rlib the daemon links as `td_pulse`.
//
// This is the ALSA PCM back end and its mixer, driven by a tone fixture, plus
// the PulseAudio protocol and the socket the daemon serves it on
// (applications/audio.md). The system image supplies the dedicated `audio`
// account (applications/audio.md#the-daemon-and-its-account) before its unit
// selects and starts this output.
const MAIN_RS: &str = include_str!("../../../td-audio/src/main.rs");
const MODULES: &[(&str, &str)] = &[
    ("allocation", include_str!("../../../td-alloc/src/lib.rs")),
    (
        "app_policy",
        include_str!("../../../td-busd/src/app_policy.rs"),
    ),
    ("alsa", include_str!("../../../td-audio/src/alsa.rs")),
    ("card", include_str!("../../../td-audio/src/card.rs")),
    ("control", include_str!("../../../td-audio/src/control.rs")),
    ("device", include_str!("../../../td-audio/src/device.rs")),
    ("mixer", include_str!("../../../td-audio/src/mixer.rs")),
    ("output", include_str!("../../../td-audio/src/output.rs")),
    ("pcm", include_str!("../../../td-audio/src/pcm.rs")),
    ("serve", include_str!("../../../td-audio/src/serve.rs")),
    ("session", include_str!("../../../td-audio/src/session.rs")),
    ("sink", include_str!("../../../td-audio/src/sink.rs")),
    ("state", include_str!("../../../td-audio/src/state.rs")),
    ("sys", include_str!("../../../td-audio/src/sys.rs")),
    ("tone", include_str!("../../../td-audio/src/tone.rs")),
    ("wav", include_str!("../../../td-audio/src/wav.rs")),
    (
        "workload_accounts",
        include_str!("../../../engine/src/workload_accounts.rs"),
    ),
];

/// The protocol codec crate the daemon links: its root and its modules, staged
/// at the crate's own path and compiled to an rlib before the daemon.
const PULSE_LIB_RS: &str = include_str!("../../../td-pulse/src/lib.rs");
const PROTOCOL_RS: &str = include_str!("../../../td-pulse-protocol/src/lib.rs");
const PULSE: &[(&str, &str)] = &[
    ("protocol", PROTOCOL_RS),
    ("lib", PULSE_LIB_RS),
    (
        "apps",
        include_str!("../../../td-pulse-protocol/src/apps.rs"),
    ),
    (
        "client",
        include_str!("../../../td-pulse-protocol/src/client.rs"),
    ),
    (
        "proto",
        include_str!("../../../td-pulse-protocol/src/proto.rs"),
    ),
    ("socket", include_str!("../../../td-pulse/src/socket.rs")),
    ("tag", include_str!("../../../td-pulse-protocol/src/tag.rs")),
    (
        "wire",
        include_str!("../../../td-pulse-protocol/src/wire.rs"),
    ),
];

/// Where a file is staged: the shared sources at the paths the crate root's
/// `#[path]` attributes name, td-pulse's in its own tree, the rest beside
/// `main.rs`.
fn staged_path(name: &str) -> String {
    // The three shared paths stay literal: the affected self-test finds each
    // `#[path]` source's staging in this text.
    match name {
        "protocol" => "{src}/td-pulse-protocol/src/lib.rs".into(),
        "allocation" => "{src}/td-alloc/src/lib.rs".into(),
        "app_policy" => "{src}/td-busd/src/app_policy.rs".into(),
        "workload_accounts" => "{src}/engine/src/workload_accounts.rs".into(),
        _ => {
            let dir = match name {
                "lib" | "socket" => "td-pulse",
                "apps" | "client" | "proto" | "tag" | "wire" => "td-pulse-protocol",
                _ => "td-audio",
            };
            format!("{{src}}/{dir}/src/{name}.rs")
        }
    }
}

#[cfg(test)]
fn declared_modules() -> Vec<String> {
    declared_in(MAIN_RS)
}

/// Every module a source text declares.
///
/// Over the WHOLE text rather than line by line: Rust does not care where the
/// newlines are, so `mod` on one line and `extra;` on the next is a declaration
/// that a per-line scan cannot see — which a confirmation pass used to put a
/// module back out of reach after the per-line version was written.
#[cfg(test)]
fn declared_in(text: &str) -> Vec<String> {
    let code: String = text
        .lines()
        .map(|line| line.split("//").next().unwrap_or(""))
        .collect::<Vec<_>>()
        .join("\n");
    let mut found = Vec::new();
    let mut words = code.split_whitespace().peekable();
    while let Some(word) = words.next() {
        if word != "mod" {
            continue;
        }
        // `mod NAME;` is a declaration; `mod NAME {` is inline and its body is
        // already inside a file this scan reads.
        if let Some(next) = words.peek() {
            if let Some(name) = next.strip_suffix(';') {
                found.push(name.to_string());
            }
        }
    }
    found
}

/// The files this recipe actually stages under `{src}`, with their contents.
#[cfg(test)]
fn staged_files() -> Vec<(String, String)> {
    recipe()
        .steps
        .unwrap_or_default()
        .into_iter()
        .filter_map(|step| match step {
            crate::types::Step::WriteFile { path, content, .. } => path
                .strip_prefix("{src}/")
                .map(|name| (name.to_string(), content)),
            _ => None,
        })
        .collect()
}

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";

    let [directory, facade, compile_facade] = crate::shared::direct_td_std(rustc);
    let [power_source, power_library] =
        crate::shared::direct_td_power(rustc, include_str!("../../../td-power/src/lib.rs"));
    let mut steps = vec![
        directory,
        facade,
        compile_facade,
        power_source,
        power_library,
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::WriteFile {
            path: "{src}/td-audio/src/main.rs".into(),
            content: MAIN_RS.into(),
            exec: false,
        },
    ];
    for (name, source) in MODULES.iter().chain(PULSE) {
        steps.push(Step::WriteFile {
            path: staged_path(name),
            content: (*source).into(),
            exec: false,
        });
    }
    steps.extend([
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_std={root}/libtd_std.rlib",
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_pulse_protocol",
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
                "dependency={root}",
                "--edition",
                "2021",
                "--crate-type",
                "rlib",
                "--crate-name",
                "td_pulse",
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
                "{src}/libtd_pulse.rlib",
                "{src}/td-pulse/src/lib.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        target_rustc(
            "{src}",
            rustc,
            &[
                "--extern",
                "td_pulse={src}/libtd_pulse.rlib",
                "--extern",
                "td_power={src}/libtd_power.rlib",
                "-L",
                "dependency={src}",
                "--extern",
                "td_std={root}/libtd_std.rlib",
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
                "{out}/bin/td-audio",
                "{src}/td-audio/src/main.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        Step::Require {
            paths: vec!["{out}/bin/td-audio".into()],
            exec: true,
        },
        split_target_debug("{out}"),
        Step::assert_static(&["{out}/bin/td-audio"]),
    ]);

    Recipe::mesboot("td-audio", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .steps(steps)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the root declares, what this recipe embeds, and what it STAGES are
    /// one set.
    ///
    /// The third is the one that was missing. `MODULES` is what the embedding
    /// loop reads, but a step written beside that loop stages a file the loop
    /// never mentions, and the crate root can reach it with `include!` — which
    /// needs no `mod` and so leaves the declaration list untouched too.
    #[test]
    fn the_recipe_embeds_exactly_the_declared_modules() {
        let mut declared = declared_modules();
        let mut written: Vec<_> = MODULES.iter().map(|(name, _)| name.to_string()).collect();
        declared.sort_unstable();
        written.sort_unstable();
        assert_eq!(written, declared);
        assert_eq!(written.len(), 17);

        let mut pulse_declared = declared_in(PULSE_LIB_RS);
        pulse_declared.extend(declared_in(PROTOCOL_RS));
        let mut pulse_written: Vec<_> = PULSE
            .iter()
            .filter(|(name, _)| !matches!(*name, "lib" | "protocol"))
            .map(|(name, _)| name.to_string())
            .collect();
        pulse_declared.sort_unstable();
        pulse_written.sort_unstable();
        assert_eq!(pulse_written, pulse_declared);
        assert_eq!(pulse_written.len(), 6);

        let mut staged: Vec<String> = staged_files().into_iter().map(|(name, _)| name).collect();
        let mut expected: Vec<String> =
            ["td-audio/src/main.rs", "td-std/src/lib.rs", "td_power.rs"]
                .into_iter()
                .map(String::from)
                .chain(
                    MODULES
                        .iter()
                        .chain(PULSE)
                        .map(|(name, _)| staged_path(name).replacen("{src}/", "", 1)),
                )
                .collect();
        staged.sort_unstable();
        expected.sort_unstable();
        assert_eq!(
            staged, expected,
            "the staged file set and the embedded module set must be the same"
        );
    }

    #[test]
    fn the_target_binary_is_static_profiled_and_split() {
        let recipe = recipe();
        let steps = recipe.steps.unwrap_or_default();
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::AssertStatic { paths } if paths == &["{out}/bin/td-audio"]
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::SplitDebugTree { root, .. } if root == "{out}"
        )));
    }

    #[test]
    fn daemon_socket_mode_matches_the_jail_contract() {
        let serve = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "serve").then_some(*source))
            .expect("serve module");
        let expected = format!(
            "pub const SOCKET_MODE: u32 = {:#o};",
            td_engine::permissions::TD_AUDIO_SOCKET_MODE
        );
        assert!(
            serve.contains(&expected),
            "td-audio must publish the mode td-jail validates: {expected}"
        );
    }

    /// The shipped text carries the surface UNSAFE.md, td-audio records, and nothing
    /// more.
    ///
    /// The crate's own confinement tests already hold this, but they hold it for
    /// the crate as host cargo lints it. This holds it for the bytes the recipe
    /// STAGES, which is what actually becomes a target binary — the two are the
    /// same text only because this table says so, and that is the claim worth
    /// checking here.
    #[test]
    fn the_staged_source_carries_only_the_amended_surface() {
        let sys = MODULES
            .iter()
            .find_map(|(name, source)| (*name == "sys").then_some(*source))
            .unwrap_or_default();
        assert!(!sys.is_empty(), "the sys module is not staged");
        assert!(sys.contains("const SYS_IOCTL: usize = 16;"));
        assert!(sys.contains("const SYS_POLL: usize = 7;"));
        assert!(sys.contains("const SYS_GETSOCKOPT: usize = 55;"));
        // Three syscalls, and no fourth: the roster is what UNSAFE.md, td-audio
        // counts.
        assert_eq!(sys.matches(concat!("const ", "SYS_")).count(), 3);
        // And the one socket option, with its level, pinned by value.
        assert!(sys.contains("const SOL_SOCKET: usize = 1;"));
        assert!(sys.contains("const SO_PEERCRED: usize = 17;"));
        // One inline-assembly block in the staged text, whatever the module
        // count. Five argument registers is one register mapping, not two.
        assert_eq!(
            MODULES
                .iter()
                .map(|(_, source)| source.matches(concat!("a", "sm!")).count())
                .sum::<usize>(),
            1
        );
        // The crate root denies unsafe, and exactly one item in the whole
        // staged tree relaxes it — the raw entry point, in `sys`. The root
        // carries no allowance of its own: a module-level one would exempt
        // every line of that module, which a review demonstrated by adding a
        // second unsafe block that no test could see.
        assert!(MAIN_RS.contains(concat!("#![deny(un", "safe_code)]")));
        assert_eq!(
            MAIN_RS
                .matches(concat!("#[allow(un", "safe_code)]"))
                .count(),
            0
        );
        // Derived from the steps this recipe EMITS, not from the module list
        // it happens to build them out of. Iterating `MODULES` scans the list;
        // a reviewer added one more `WriteFile` under `{src}` and an `include!`
        // in the root, and that extra file — carrying its own allowance and a
        // dereference — was staged, compiled and shipped while every assertion
        // here passed, because nothing tied what is scanned to what is staged.
        let files = staged_files();
        assert!(
            files.iter().any(|(name, _)| name == "td-audio/src/main.rs"),
            "the crate root is staged"
        );
        let staged: String = files.iter().map(|(_, text)| text.as_str()).collect();
        assert_eq!(
            staged.matches(concat!("#[allow(un", "safe_code)]")).count(),
            1
        );
        assert!(!staged.contains(concat!("#![allow(un", "safe_code)]")));
        // And every form of the keyword, not only a block. Whitespace is
        // squeezed first: the staged text is real source, so `unsafe {` and
        // `unsafe{` are the same region and only one of them is a literal.
        // Comments are stripped first, and not for tidiness: `sys.rs` and the
        // crate's own confinement tests NAME the refused forms in prose, which
        // is the point of a refusal being recorded. A scan that read its own
        // documentation would make every one of those files a violation.
        let code: String = staged
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");
        let squeezed: String = code.chars().filter(|c| !c.is_whitespace()).collect();
        for (form, expected) in [
            ("{", 1usize),
            ("fn", 0),
            ("impl", 0),
            ("trait", 0),
            ("extern", 0),
        ] {
            let uses = squeezed
                .matches(&format!("{}{form}", concat!("un", "safe")))
                .count();
            assert_eq!(
                uses,
                expected,
                "the staged tree has {uses} `{}{form}`, expected {expected}",
                concat!("un", "safe")
            );
        }
        for (name, source) in MODULES {
            if *name == "sys" {
                continue;
            }
            assert!(
                !source.contains(concat!("un", "safe {")),
                "the staged {name} module contains an unsafe block"
            );
        }
        // THE bound, over the bytes that actually ship. Everything above
        // matches a shape in text with line comments stripped and whitespace
        // squeezed, and a review walked past all of it three ways: a block
        // comment between the keyword and its form (not whitespace, not
        // stripped), a conditional attribute (not the literal), and `//` inside
        // a string literal (blinds the strip for the rest of the line). Each
        // compiled, ran, and passed this scan.
        //
        // Counting the keyword cannot be walked past. Rust has one spelling of
        // it, and text that merely mentions it pushes the count up rather than
        // down — the direction that fails closed. The crate's own tests pin the
        // same numbers; this pins them over the staged tree, which is what a
        // build puts in the image.
        let keyword = concat!("un", "safe");
        for (name, text) in &files {
            let uses = text.matches(keyword).count();
            let expected = match name.as_str() {
                "td-audio/src/main.rs" => KEYWORD_USES_IN_MAIN,
                "td-audio/src/sys.rs" => KEYWORD_USES_IN_SYS,
                "td-pulse/src/lib.rs" | "td-pulse-protocol/src/lib.rs" => {
                    KEYWORD_USES_IN_PULSE_ROOT
                }
                "td-alloc/src/lib.rs" => KEYWORD_USES_IN_ALLOCATION,
                "td-std/src/lib.rs" | "td_power.rs" => {
                    assert!(text.contains(concat!("#![forbid(un", "safe_code)]")));
                    1
                }
                _ => 0,
            };
            assert_eq!(
                uses, expected,
                "the staged {name} names the keyword {uses} times, and the \
                 roster says {expected}"
            );
        }
        // A conditional attribute can spell any other attribute, including the
        // allowance counted above and a `path` that redirects a module out of
        // this list entirely. Nothing here needs one.
        assert!(
            !staged.contains(concat!("#[cfg_", "attr(")),
            "the staged tree writes an attribute conditionally"
        );
        // No module is declared anywhere but the three crate roots. One declared in `sys`
        // would resolve to `sys/extra.rs`, which this recipe stages nowhere and
        // no scan here reads — a confirmation pass put a back door there and
        // every assertion passed. Each staged module has no submodules, so the build would
        // fail on the missing file; failing in the scan says why.
        for (name, text) in &files {
            if matches!(
                name.as_str(),
                "td-audio/src/main.rs" | "td-pulse/src/lib.rs" | "td-pulse-protocol/src/lib.rs"
            ) {
                continue;
            }
            assert!(
                declared_in(text).is_empty(),
                "the staged {name} declares a submodule"
            );
        }
        // And nothing pulls in a file by path. `include!` needs no `mod`, so a
        // file named by neither list is read by the compiler and by no scan.
        assert!(
            !staged.contains(concat!("incl", "ude!")),
            "the staged tree includes a file by path"
        );
        // And no block comments: one splits the keyword from its form, and from
        // an attribute's contents, while still compiling — which is what walked
        // past the shape assertions above.
        assert!(
            !staged.contains(concat!("/", "*")),
            "the staged tree writes a block comment"
        );
    }

    /// The staged `sys` module: the scoped allowance, and the block it scopes.
    ///
    /// Exactly the tokens that must be there and not one more. A pin with slack
    /// in it is a budget an attacker spends — delete a sentence naming the
    /// keyword, add a region that uses it, and the total is unchanged. So no
    /// comment in either file names it, and every added region moves a count.
    const KEYWORD_USES_IN_SYS: usize = 2;
    /// And the staged crate root: the crate-level denial, and nothing else.
    const KEYWORD_USES_IN_MAIN: usize = 1;
    /// And the codec crate's root: its crate-level prohibition, and nothing
    /// else. Its modules name the keyword nowhere.
    const KEYWORD_USES_IN_PULSE_ROOT: usize = 1;
    /// And td-alloc's source, staged as a module: its own module-level
    /// prohibition, and nothing else.
    const KEYWORD_USES_IN_ALLOCATION: usize = 1;

    /// The two applications/audio.md#reaching-the-hardware bounds that would be invisible in a
    /// passing build: no mmap machinery, and the card control device named in production code by
    /// the card's mixer alone ("The card's mixer").
    #[test]
    fn the_staged_source_refuses_the_mmap_ring_and_confines_the_control_device() {
        // Every staged file, td-pulse's included: the daemon links the codec,
        // so a refused name there reaches the binary as surely as one in
        // td-audio's own tree.
        let files = staged_files();
        assert!(files
            .iter()
            .any(|(name, _)| name == "td-pulse-protocol/src/proto.rs"));
        const NODE: &str = concat!("/dev/snd/cont", "rolC");
        for (name, source) in &files {
            assert!(
                !source.contains(concat!("SNDRV_PCM_IOCTL_", "SYNC_PTR")),
                "the staged {name} reaches for the mapped-ring interface"
            );
            if name == "td-audio/src/card.rs" {
                // Its production code, comments aside, names the node once.
                let production = source.split("#[cfg(test)]").next().unwrap_or("");
                let code: usize = production
                    .lines()
                    .map(|line| line.split("//").next().unwrap_or("").matches(NODE).count())
                    .sum();
                assert_eq!(code, 1, "the staged card mixer names its node once");
            } else {
                assert!(
                    !source.contains(NODE),
                    "the staged {name} names the card control device"
                );
            }
        }
        assert!(files.iter().any(|(name, _)| name == "td-audio/src/card.rs"));
    }
}
