//! td-recipe-eval — emit / list recipes from the Rust catalog.
//!
//! Subcommands (recipes):
//!   list                  print every recipe's `.ts` file stem, one per line
//!   emit STEM             print STEM's recipe as canonical JSON (the wire format
//!                         the build path consumes)
//!   check-list            print recipe stems that own checks
//!   check-count STEM      print how many check bodies STEM owns
//!   check-script STEM [INDEX]
//!                         print STEM's owned check bodies; INDEX is 1-based and
//!                         emits a single body
//!   check-run STEM [INDEX]
//!                         run one recipe-owned package check through the Rust
//!                         runner instead of sourcing tests/ ladder helpers
//!   build-run TARGET [OUTPUT_STEM ...]
//!                         build a catalog target through the same Rust recipe
//!                         runner and print machine-readable local output paths
//!   check-history [CHECK...] | --record CHECK OUTCOME SECS | --durations
//!                         per check, from this machine's check history: runs
//!                         executed and memoized, median and longest wall time,
//!                         and the last run's outcome and why it ran;
//!                         `--durations` prints `CHECK<TAB>SECS` medians only
//!   oracle-memo ORACLE [--forget KEY | --record KEY]
//!                         the integration tier's result memo: `hit KEY` when
//!                         ORACLE passed here with every input it boots
//!                         unchanged, else `miss KEY WHY`; forget or record a
//!                         pass under KEY
//!   clear-store           reset the shared work dir (seed store/db + shared
//!                         build-cache); the next build re-derives seeds and
//!                         rebuilds from them. The only path that clears
//!                         persisted state
//!   gc-store [--dry-run]  reclaim shared build-cache entries and memos no
//!                         worktree's last run of a build or check needed;
//!                         what those runs recorded stays, with everything it
//!                         references
//!   compose-iso OUTPUT KERNEL INITRAMFS [ISO-NAME=FILE ...]
//!                         stream built inputs into a retained hybrid ISO;
//!                         no build, signing, device access or live-profile creation
//!   test-iso ISO [--usb]  interactively boot an ISO and disposable install disk
//!   publish [--test] [--config FILE]  build, sign and upload a release
//!   build-iso [--out FILE] [--force]  write a bootable td installation ISO
//!   server-image [--out FILE] [--user NAME] [--authorized-keys FILE]... [--size GIB] [--vhd | --iso]
//!                         write server-x86-64 to a UEFI disk image, or with
//!                         --iso a live medium, that admits
//!                         NAME (default $USER) over SSH with the given keys
//!                         (default the Ed25519 ~/.ssh/*.pub)
//!   bundle [--out DIR] [--raw] [--zlib] [--force]
//!                         build system-x86-64 and write a redistributable demo
//!                         VM — the boot payloads plus a POSIX-sh `start`
//!                         launcher — so the system can be tried on a machine
//!                         that has qemu and has never built td
//!   warm [TARGET] [--flathub]
//!                         fetch missing declared inputs (default
//!                         system-x86-64), building nothing; `--flathub` also
//!                         exports the declared Flathub refs into the host's
//!                         feed. The host-side operator commands (`run`,
//!                         `qemu-boot*`) warm from a terminal
//!   payload-closure [TARGET...]
//!                         print APPLICATIONS.md §B.8's closure answer for
//!                         TARGET (default system-x86-64): how many recipes
//!                         the closure holds, how many of them §B.8's mark does
//!                         not cover, how many audited seed inputs they declare,
//!                         and every marked foreign payload by name
//!   application-closure TARGET
//!                         build an application and prove its compiled full-path
//!                         runtime edge through the registered store closure
//!   vendor-warm-args [TARGET]
//!                         print the `td-feed warm ...` argv that vendors each
//!                         locked rung of TARGET's graph, one tab-separated
//!                         argv per line (the recipe stem last)
//!   source-pins           print recipe-owned fixed-output source pins as:
//!                         <key>\t<url>\t<sha256>\t<file>
//!   source-watches        print where upstream announces each pin's
//!                         releases, for `td-feed outdated`, as:
//!                         <key>\t<version>\tindex\t<index>\t<pattern>
//!                         (`points` for a stable-releases-only index)
//!                         or <key>\t<version>\theld\t<reason>
//!   build-root-pins       print the Debian build root's layer and .deb pins
//!                         (recipes/src/debian-root.lock) in the same form
//!   build-root-seed       place the build root in the seed store from its
//!                         warmed pins and print the seed store, the seed
//!                         db and the ladder lock (td-crypto's portable kit
//!                         reads them and holds that lock shared)
//!   source-pin STEM       print the fixed-output source pin(s) owned by STEM
//!                         in the same tab-separated form
//!   install-fonts-plan    print what `td-builder install-fonts` installs:
//!                         each face recipe's directory, its archive pin
//!                         and members or its file pins, and its notice
//!                         pins, tab-separated
//! This is the loop tool the `recipe-rs` gate drives AND the corpus consumer
//! entry (replacing `ts-emit` on the boa path). (The system-spec subcommands —
//! list-specs/emit-spec/verify-spec — were retired with the guix-system museum
//! tier: their only real consumer was the deleted spec-diff differential.)

use std::process::exit;

use td_recipe::catalog;

// checks/provisioned_account.rs mounts td-encoding, which names its heap
// types as td-std's `string` and `vec`: those are alloc's modules, and this
// workspace takes no crate beyond its own, so alloc stands in under that
// name. td-encoding's tests hold it to those two.
extern crate alloc as td_std;

#[path = "td_recipe_eval/check_runner.rs"]
mod check_runner;
#[path = "td_recipe_eval/checks/mod.rs"]
mod checks;
#[path = "td_recipe_eval/gc_roots.rs"]
mod gc_roots;
#[path = "td_recipe_eval/iso_image.rs"]
mod iso_image;
#[path = "td_recipe_eval/local_source_roster.rs"]
mod local_source_roster;
#[path = "td_recipe_eval/publish.rs"]
mod publish;
#[path = "td_recipe_eval/seed_digests.rs"]
mod seed_digests;
#[path = "td_recipe_eval/warm.rs"]
mod warm;
// td-ui's outline face and td-compositor's Unifont, so a screen check draws
// the compositor's chrome text as td-compositor/src/text.rs draws it
// (qemu_boot/update.rs, `BarText`). Each sits at the root, where its
// `crate::` paths look: `face` asks `font` for a stand-in, `font` reads
// `font_data`, and `coverage` grows its scratch through `allocation`,
// td-engine's mount of td-alloc.
#[allow(dead_code, reason = "shared td-ui outline face")]
#[path = "../../../td-ui/src/atlas.rs"]
mod atlas;
#[allow(dead_code, reason = "shared td-ui outline face")]
#[path = "../../../td-ui/src/coverage.rs"]
mod coverage;
#[allow(dead_code, reason = "shared td-ui outline face")]
#[path = "../../../td-ui/src/face.rs"]
mod face;
#[allow(dead_code, reason = "shared td-ui outline face")]
#[path = "../../../td-ui/src/face_file.rs"]
mod face_file;
#[allow(dead_code, reason = "shared td-compositor Unifont")]
#[path = "../../../td-compositor/src/font.rs"]
mod font;
#[allow(dead_code, reason = "shared td-compositor Unifont")]
#[path = "../../../td-compositor/src/font_data.rs"]
mod font_data;
#[allow(dead_code, reason = "shared td-ui outline face")]
#[path = "../../../td-ui/src/sfnt.rs"]
mod sfnt;
/// td-ui's test encoder: real sfnt bytes for the screen oracles' tests.
#[cfg(test)]
#[path = "../../../td-ui/tests/fonts/mod.rs"]
mod test_fonts;
use td_engine::allocation;
// SHA-256 lives in the shared, std-only td-engine (one copy for td-recipe-eval +
// td-builder). Re-exported at crate root so existing `crate::sha256::` paths are
// unchanged.
use td_engine::sha256;

fn die(msg: &str) -> ! {
    eprintln!("td-recipe-eval: {msg}");
    exit(2);
}

/// check-run/build-run errors, as a code a caller can branch on without
/// parsing stderr prose. The two unhappy endings that look alike from outside
/// get DIFFERENT codes, because a caller must tolerate one and never the other:
///
/// - a HOST gap (`HOST_GAP`) — nothing here can do the work, e.g. no toolchain
///   reachable in the loop sandbox. Exits `EXIT_UNPROVISIONED` and prints the
///   sentinel, which is what gate-run reads as a tolerated skip.
/// - a planning-time provenance rejection (`PROVENANCE_REJECTED`) — the
///   bootstrap graph cannot be realized with admissible inputs on ANY host (re
///   #469). Exits `EXIT_PROVENANCE_REJECTED`. It shared 69 with the host gap
///   until this split, so a caller reading the number alone could not tell a
///   machine that cannot run the work from a chain that nothing can build.
///
/// Every other error keeps the usage exit (2).
fn die_runner(msg: &str) -> ! {
    eprintln!("td-recipe-eval: {msg}");
    if msg.starts_with(check_runner::HOST_GAP) {
        eprintln!("{}", td_engine::exit::UNPROVISIONED_SENTINEL);
        exit(td_engine::exit::EXIT_UNPROVISIONED);
    }
    if msg.starts_with(check_runner::PROVENANCE_REJECTED) {
        exit(td_engine::exit::EXIT_PROVENANCE_REJECTED);
    }
    exit(2);
}

fn lookup_or_die(stem: &str) -> td_recipe::types::Recipe {
    match catalog::lookup(stem) {
        Some(r) => r,
        None => die(&format!("unknown recipe stem '{stem}' (try `list`)")),
    }
}

fn recipe_has_check(r: &td_recipe::types::Recipe) -> bool {
    !recipe_checks(r).is_empty()
}

fn recipe_checks(r: &td_recipe::types::Recipe) -> Vec<&td_recipe::types::RecipeCheck> {
    r.checks
        .as_ref()
        .map(|xs| xs.iter().collect())
        .unwrap_or_default()
}

fn print_source_pins() {
    for pin in td_recipe::source_pins::all() {
        println!("{}\t{}\t{}\t{}", pin.key, pin.url, pin.sha256, pin.file);
    }
}

fn print_source_watches() {
    use td_recipe::source_watches::Watch;
    let watches = td_recipe::source_watches::all().unwrap_or_else(|e| die(&e));
    for pin in watches {
        let (key, version) = (pin.key, pin.version);
        match pin.watch {
            Watch::Index { index, pattern } => {
                println!("{key}\t{version}\tindex\t{index}\t{pattern}")
            }
            Watch::PointReleases { index, pattern } => {
                println!("{key}\t{version}\tpoints\t{index}\t{pattern}")
            }
            Watch::Line {
                index,
                pattern,
                line,
            } => println!("{key}\t{version}\tline\t{line}\t{index}\t{pattern}"),
            Watch::Held(reason) => println!("{key}\t{version}\theld\t{reason}"),
        }
    }
}

/// A separate verb from `source-pins`, so no consumer that resolves a seed or
/// lock input by key or file can meet a build-root pin.
fn print_build_root_pins() {
    let pins = td_recipe::source_pins::build_root_pins().unwrap_or_else(|e| die(&e));
    for pin in pins {
        println!("{}\t{}\t{}\t{}", pin.key, pin.url, pin.sha256, pin.file);
    }
}

fn print_recipe_source_pins(stem: &str) {
    let recipe = lookup_or_die(stem);
    let Some(pins) = recipe.source_pins else {
        die(&format!(
            "recipe `{stem}' declares no fixed-output source pin"
        ));
    };
    if pins.is_empty() {
        die(&format!(
            "recipe `{stem}' declares no fixed-output source pin"
        ));
    }
    for pin in pins {
        println!("{}\t{}\t{}\t{}", pin.key, pin.url, pin.sha256, pin.file);
    }
}

fn check_index(arg: Option<&String>) -> Option<usize> {
    let s = arg?;
    let n = s
        .parse::<usize>()
        .unwrap_or_else(|_| die(&format!("check index '{s}' is not a positive integer")));
    if n == 0 {
        die("check index must be 1-based");
    }
    Some(n)
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("list") => {
            for (stem, _) in catalog::all() {
                println!("{stem}");
            }
        }
        Some("emit") => {
            let stem = args.get(2).unwrap_or_else(|| die("usage: emit STEM"));
            if let Err(e) = check_runner::ensure_emit_allowed(stem) {
                die(&e);
            }
            println!("{}", lookup_or_die(stem).to_json().to_canonical());
        }
        Some("check-list") => {
            // `--reaching ENTRY...` lists only the checks a change to those
            // top-level directories or paths can reach. A scope nothing
            // reads lists every check and says so first, as a `# ` line on
            // stdout, which the gate prints and a reader of the list skips:
            // narrowing on a miss is the failure that hides, listing
            // everything the one that only costs time, and the gate keeps
            // the evaluator's stderr only on failure. A narrowed list says
            // why each check is on it, as `# reach: CHECK: WHY` lines.
            let reach = match args.get(2).map(String::as_str) {
                None => None,
                Some("--reaching") => {
                    let scope: Vec<&str> = args.iter().skip(3).map(String::as_str).collect();
                    match check_runner::checks_reaching(&scope) {
                        Ok(set) => {
                            for (check, why) in &set {
                                println!("# {}{check}: {why}", check_runner::REACH_NOTE);
                            }
                            Some(set)
                        }
                        Err(e) => {
                            println!("# scope miss: {e}; listing every check");
                            None
                        }
                    }
                }
                Some(other) => die(&format!(
                    "check-list: unexpected argument `{other}` (usage: check-list \
                     [--reaching DIR|PATH...])"
                )),
            };
            for (stem, r) in catalog::all() {
                if recipe_has_check(&r) && reach.as_ref().is_none_or(|set| set.contains_key(stem)) {
                    println!("{stem}");
                }
            }
        }
        Some("check-count") => {
            let stem = args.get(2).unwrap_or_else(|| die("usage: check-count STEM"));
            let r = lookup_or_die(stem);
            println!("{}", recipe_checks(&r).len());
        }
        Some("check-script") => {
            let stem = args
                .get(2)
                .unwrap_or_else(|| die("usage: check-script STEM [INDEX]"));
            let index = check_index(args.get(3));
            let r = lookup_or_die(stem);
            let checks = recipe_checks(&r);
            if checks.is_empty() {
                die(&format!("{stem} owns no checks"));
            }
            if let Some(i) = index {
                match checks.get(i - 1) {
                    Some(c) => println!("{}", c.script),
                    None => die(&format!(
                        "{stem} owns only {} check(s); index {i} is out of range",
                        checks.len()
                    )),
                }
            } else {
                for c in checks {
                    println!("{}", c.script);
                }
            }
        }
        Some("check-run") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::cli(rest) {
                die_runner(&e);
            }
        }
        Some("build-run") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::build_cli(rest) {
                die_runner(&e);
            }
        }
        Some("gc-store") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::gc_store_cli(rest) {
                die_runner(&e);
            }
        }
        Some("check-history") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::check_history_cli(rest) {
                die(&e);
            }
        }
        Some("oracle-memo") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::oracle_memo_cli(rest) {
                die_runner(&e);
            }
        }
        Some("clear-store") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::clear_store_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-secret-system") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_secret_system_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-login-system") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_login_system_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-secret") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_secret_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-boot") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_cli(rest) {
                die_runner(&e);
            }
        }
        Some("compose-iso") => {
            if let Err(error) = iso_image::cli(args.get(2..).unwrap_or(&[])) {
                die(&error);
            }
        }
        Some("publish-build") => {
            if let Err(error) = publish::build_cli(args.get(2..).unwrap_or(&[])) {
                die(&error);
            }
        }
        Some("publish") => {
            if let Err(error) = publish::cli(args.get(2..).unwrap_or(&[])) {
                die(&error);
            }
        }
        Some("build-iso") => {
            if let Err(error) = check_runner::build_iso_cli(args.get(2..).unwrap_or(&[]), None) {
                die_runner(&error);
            }
        }
        Some("server-image") => {
            if let Err(error) = check_runner::server_image_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("test-iso") => {
            if let Err(error) = checks::qemu_boot::test_iso::cli(args.get(2..).unwrap_or(&[])) {
                die(&error);
            }
        }
        Some("qemu-boot-live") => {
            if let Err(error) = check_runner::qemu_boot_live_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("qemu-install-system") => {
            if let Err(error) = check_runner::qemu_install_system_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("qemu-install-encrypted") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(error) = check_runner::qemu_install_encrypted_cli(rest) {
                die_runner(&error);
            }
        }
        Some("qemu-boot-encrypted") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(error) = check_runner::qemu_boot_encrypted_cli(rest) {
                die_runner(&error);
            }
        }
        Some("qemu-install") => {
            if let Err(error) = check_runner::qemu_install_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("qemu-boot-media") => {
            if let Err(error) = check_runner::qemu_boot_media_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("qemu-boot-uefi") => {
            if let Err(error) = check_runner::qemu_boot_uefi_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("qemu-boot-erofs") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_erofs_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-update") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(error) = checks::qemu_boot::update::run_cli(rest) {
                die(&error);
            }
        }
        Some("qemu-boot-system") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_system_cli(rest) {
                die_runner(&e);
            }
        }
        Some(command @ ("native-boot-server" | "native-install")) => {
            if let Err(e) = check_runner::native_boot_cli(command, args.get(2..).unwrap_or(&[])) {
                die_runner(&e);
            }
        }
        Some("qemu-boot-server") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_server_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-deploy-rollback") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_deploy_rollback_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-remote-desktop") => {
            if let Err(error) = check_runner::qemu_remote_desktop_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&error);
            }
        }
        Some("qemu-admin-update") => {
            if let Err(e) = check_runner::qemu_admin_update_cli(args.get(2..).unwrap_or(&[])) {
                die_runner(&e);
            }
        }
        Some("qemu-boot-audio") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_audio_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-boot-audio-hotplug") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_audio_hotplug_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-boot-session") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_session_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-boot-net") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_net_cli(rest) {
                die_runner(&e);
            }
        }
        Some("qemu-boot-kexec") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::qemu_boot_kexec_cli(rest) {
                die_runner(&e);
            }
        }
        Some("run") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::run_cli(rest) {
                die_runner(&e);
            }
        }
        Some("bundle") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::bundle_cli(rest) {
                die_runner(&e);
            }
        }
        Some("warm") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::warm_cli(rest) {
                die_runner(&e);
            }
        }
        Some("verify-store") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::verify_store_cli(rest) {
                die_runner(&e);
            }
        }
        Some("payload-closure") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::payload_closure_cli(rest) {
                die_runner(&e);
            }
        }
        Some("application-closure") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::application_closure_cli(rest) {
                die_runner(&e);
            }
        }
        Some("vendor-warm-args") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = warm::vendor_warm_args_cli(rest) {
                die_runner(&e);
            }
        }
        Some("source-pins") => {
            if args.get(2).is_some() {
                die("usage: source-pins");
            }
            print_source_pins();
        }
        Some("source-watches") => {
            if args.get(2).is_some() {
                die("usage: source-watches");
            }
            print_source_watches();
        }
        Some("build-root-pins") => {
            if args.get(2).is_some() {
                die("usage: build-root-pins");
            }
            print_build_root_pins();
        }
        Some("build-root-seed") => {
            let rest = args.get(2..).unwrap_or(&[]);
            if let Err(e) = check_runner::build_root_seed_cli(rest) {
                die_runner(&e);
            }
        }
        Some("source-pin") => {
            let stem = args.get(2).unwrap_or_else(|| die("usage: source-pin STEM"));
            if args.get(3).is_some() {
                die("usage: source-pin STEM");
            }
            print_recipe_source_pins(stem);
        }
        Some("install-fonts-plan") => {
            if args.get(2).is_some() {
                die("usage: install-fonts-plan");
            }
            match catalog::install_fonts_plan() {
                Ok(lines) => {
                    for line in lines {
                        println!("{line}");
                    }
                }
                Err(e) => die(&e),
            }
        }
        Some("seed-digests") => {
            if args.get(2).is_some() {
                die("usage: seed-digests");
            }
            if let Err(e) = check_runner::seed_digests_cli() {
                die_runner(&e);
            }
        }
        Some("local-source-roster") => {
            let check = match (args.get(2).map(String::as_str), args.get(3)) {
                (None, _) => false,
                (Some("--check"), None) => true,
                _ => die("usage: local-source-roster [--check]"),
            };
            // `die`, not `die_runner`: a stale COMMITTED roster is a hard failure to fix
            // in the tree. die_runner would map its `provenance rejected' prose to 69,
            // the code a gate runner reads as UNPROVISIONED and tolerates as a SKIP —
            // the one outcome that would make this gate vacuous.
            if let Err(e) = check_runner::local_source_roster_cli(check) {
                die(&e);
            }
        }
        _ => die("usage: td-recipe-eval list|emit|check-list|check-count|check-script|check-run|build-run|check-history|clear-store|gc-store|qemu-secret|qemu-secret-system|qemu-login-system|qemu-boot|qemu-boot-uefi|qemu-boot-media|qemu-install|qemu-install-system|qemu-install-encrypted|qemu-boot-encrypted|qemu-boot-live|compose-iso|build-iso|server-image|test-iso|qemu-boot-erofs|qemu-boot-system|qemu-boot-audio|qemu-boot-audio-hotplug|qemu-deploy-rollback|qemu-admin-update|qemu-remote-desktop|qemu-update|qemu-boot-net|qemu-boot-kexec|run|bundle|warm|verify-store|payload-closure|application-closure|vendor-warm-args|source-pins|source-watches|build-root-pins|build-root-seed|source-pin|seed-digests|local-source-roster"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every recipe that owns checks owns exactly the bodies the catalog
    /// declares — the count `check-count` reports and `recipe-checks` loops over.
    #[test]
    fn checked_recipes_own_their_check_bodies() {
        for stem in [
            "linux-x86-64-test",
            "td-btrfs-test",
            "ca-certificates-test",
            "td-boot-test",
            "td-install-test",
            "rust-userland-auto-test",
            "rust-toolchain-test",
        ] {
            let r = catalog::lookup(stem).unwrap();
            assert_eq!(recipe_checks(&r).len(), 1, "{stem}");
            assert!(recipe_has_check(&r), "{stem}");
        }
    }

    #[test]
    fn unchecked_recipes_have_zero_check_bodies() {
        let uutils = catalog::lookup("uutils").unwrap();
        assert_eq!(recipe_checks(&uutils).len(), 0);
    }

    #[test]
    fn recipe_check_bodies_delegate_to_the_rust_runner() {
        for (stem, count) in [
            ("rust-toolchain", 1),
            ("linux-x86-64-test", 1),
            // linux-x86-64 itself registers NO check: its qemu boot is a
            // host-side tool (`td-recipe-eval qemu-boot`), not a sandboxed gate
            // check, because a qemu boot needs host qemu the gate sandbox hides
            // (re #529). Its in-sandbox coverage is linux-x86-64-test above.
            ("td-btrfs-test", 1),
            ("ca-certificates-test", 1),
            ("td-boot-test", 1),
            ("td-install-test", 1),
            ("rust-userland-auto-test", 1),
            ("rust-toolchain-test", 1),
            ("tzdata", 1),
        ] {
            let recipe = catalog::lookup(stem).unwrap();
            let checks = recipe_checks(&recipe);
            assert_eq!(checks.len(), count);
            for (index, check) in checks.iter().enumerate() {
                let check_index = index + 1;
                let script = &check.script;
                assert!(check.runner.is_some());
                assert!(script.contains(&format!("check-run {stem} {check_index}")));
                assert!(!script.contains(". tests/cache-lib.sh"));
                assert!(!script.contains(". tests/ladder-lib.sh"));
                assert!(!script.contains(". tests/x86_64-cross-fns.sh"));
            }
        }
    }

    #[test]
    fn source_pins_cli_surface_has_the_reviewed_count() {
        let pins = td_recipe::source_pins::all();
        // source_pins::tests::catalog_carries_all_legacy_source_locks names
        // each of them.
        assert_eq!(pins.len(), 147);
        assert!(pins.iter().all(|pin| pin.key != "stage0-source"));
        // The build root lists through `build-root-pins` alone.
        assert!(pins.iter().all(|pin| !pin.key.starts_with("debian-root-")));
        assert!(pins.iter().any(|pin| pin.key == "ca-certificates-source"));
        assert!(pins.iter().any(|pin| pin.key == "tzdata-source"));
        assert!(pins
            .iter()
            .any(|pin| pin.key == "jetbrains-mono-nerd-font-source"));
        assert!(pins
            .iter()
            .any(|pin| pin.key == "noto-fonts-license-source"));
        for key in [
            "rust-rustc-dist",
            "rust-std-dist",
            "rust-cargo-dist",
            "rust-clippy-dist",
            "rust-rustfmt-dist",
        ] {
            assert!(pins.iter().any(|pin| pin.key == key), "{key}");
        }
        assert!(pins.iter().any(|pin| pin.key == "uutils-source"));
        assert!(pins
            .iter()
            .any(|pin| pin.key == "ripgrep-seed-source" && pin.foreign()));
        assert!(pins
            .iter()
            .all(|pin| pin.key != "btrfs-progs-x86-64-source"));
        assert!(pins
            .iter()
            .all(|pin| pin.key != "util-linux-libs-x86-64-source"));
        for key in [
            "cryptsetup-x86-64-source",
            "json-c-x86-64-source",
            "libdevmapper-x86-64-source",
            "popt-x86-64-source",
        ] {
            assert!(pins.iter().all(|pin| pin.key != key), "retired pin {key}");
        }
    }

    #[test]
    fn rust_userland_recipes_own_their_fixed_output_source_pins() {
        let platform: Vec<String> = ["rust-toolchain", "td-link", "glibc-x86-64"]
            .into_iter()
            .map(str::to_string)
            .collect();
        let ripgrep = catalog::lookup("ripgrep").unwrap();
        assert_eq!(ripgrep.source_input.as_deref(), Some("ripgrep-source"));
        assert_eq!(ripgrep.native_inputs.as_deref(), Some(platform.as_slice()));
        assert_eq!(
            ripgrep.cargo_lock.as_deref(),
            Some("recipes/locks/ripgrep/Cargo.lock")
        );
        let pins = ripgrep.source_pins.unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].key, "ripgrep-source");
        assert_eq!(
            pins[0].sha256,
            "a30750b6d0743bfdd2656ebbaf4555aa278c43144b84bc389bcbfa399485ec71"
        );

        let fd = catalog::lookup("fd").unwrap();
        assert_eq!(fd.source_input.as_deref(), Some("fd-source"));
        assert_eq!(fd.native_inputs.as_deref(), Some(platform.as_slice()));
        assert_eq!(
            fd.cargo_lock.as_deref(),
            Some("recipes/locks/fd/Cargo.lock")
        );
        let pins = fd.source_pins.unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(pins[0].key, "fd-source");
        assert_eq!(
            pins[0].sha256,
            "d3d01f6d39c2cc05c28551a22ae66f82ef1526176ca9ad52073323528a7609f7"
        );

        let uutils = catalog::lookup("uutils").unwrap();
        assert_eq!(uutils.no_default_features, Some(true));
        let features = uutils.features.as_deref().unwrap();
        // Applets are selected individually, never via an aggregate: the aggregates
        // (`unix`/`feat_Tier1`/the `feat_require_unix_*` groups) pull the checksum,
        // factor, pager, and stdbuf crate subtrees we never ship. (The exact
        // feature<->/bin farm equality is asserted in system-x86-64.rs.)
        for expected in ["ls", "cat", "cp", "chmod", "id", "date", "mknod"] {
            assert!(
                features.iter().any(|feature| feature == expected),
                "missing shipped applet feature '{expected}'"
            );
        }
        for banned in [
            "unix",
            "stdbuf",
            "feat_Tier1",
            "feat_common_core",
            "feat_require_unix_core",
            "feat_require_unix_hostid",
            "feat_require_unix_utmpx",
        ] {
            assert!(
                !features.iter().any(|feature| feature == banned),
                "aggregate/unshipped feature '{banned}' must not be selected"
            );
        }
        let pins = uutils.source_pins.unwrap();
        assert_eq!(pins.len(), 1);
        let pin = pins.first().unwrap();
        assert_eq!(pin.key, "uutils-source");
        assert_eq!(
            pin.sha256,
            "a179dc3f3af0389cbd0a8d238ea047abbd72b47225bb49cbadb9a3824a44938e"
        );
    }

    #[test]
    fn build_run_rejects_unknown_targets_before_setup() {
        let err = check_runner::build_cli(&["not-a-recipe".to_string()]).unwrap_err();
        assert!(err.contains("unknown recipe stem 'not-a-recipe'"));
    }

    // The `recipe-rs` gate's (A) coverage leg (formerly tests/recipe-rs.sh, driven
    // over the `emit`/`verify` CLI subprocess) is ALREADY a plain unit test:
    // catalog::tests::every_recipe_emits_canonical_json_and_round_trips covers
    // "every recipe emits valid, round-tripping JSON" — no need to duplicate it
    // here, `cargo test --manifest-path recipes/Cargo.toml` already runs both.
    // (`verify` itself is gone — it was a boa-migration oracle with no live
    // caller left once this discrimination check moved off the CLI.)
    //
    // (C) discrimination leg (negative control): two different recipes' canonical
    // JSON must differ — the always-on proof that a JSON comparison actually
    // discriminates a mismatch, not a vacuous always-equal check.
    #[test]
    fn a_mismatched_recipe_is_discriminated() {
        let td_boot = catalog::lookup("td-boot-test")
            .expect("td-boot-test recipe must exist (negative-control fixture)");
        let td_install = catalog::lookup("td-install-test")
            .expect("td-install-test recipe must exist (negative-control fixture)");
        assert_ne!(
            td_boot.to_json().to_canonical(),
            td_install.to_json().to_canonical(),
            "td-boot-test and td-install-test canon-equal — a JSON comparison would not discriminate a mismatch"
        );
    }
}

#[cfg(test)]
#[path = "../../../td-fs/src/temp_dir.rs"]
mod test_temp;
