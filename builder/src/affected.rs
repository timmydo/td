//! affected-checks — `td-builder affected-checks` (rust-migration C1).
//!
//! Maps a branch's changed paths to a right-sized check set and decides whether the
//! full `td-builder check` is waived or required — the local pre-push gate
//! (AGENTS.md §"Tests"). This is the cutover of
//! `tools/affected-checks.sh`: the 1284-line shell dispatcher is DELETED and callers
//! invoke this subcommand directly.
//!
//! Proven equivalent before the shell was removed (directive 4 — own, then diverge):
//! the development PR diffed this port's `--path` output byte-for-byte against the
//! live shell over 180+ paths. With the shell retired, the durable guards that
//! remain are `run_self_test` ported to native Rust `#[test]`s (the dynamic mapping,
//! over the real `gate_defs`/`tests` tree) + `renders_exact_output_for_static_paths`
//! (frozen full-render byte-equality) — both run every PR via the required
//! `cargo-test` job / `check-engine` smoke.
//!
//! Surfaces preserved exactly: `--run`, `--committed-only`, `--base REF`,
//! `--path FILE`, `--self-test`, `--help`. The mapping `case` arms are mirrored
//! IN ORDER (first match wins); the renderer reproduces the shell stdout
//! byte-for-byte.
//!
//! The shell rooted itself with `cd "$(dirname "$0")/.."`; the subcommand resolves
//! the repo root via `git rev-parse --show-toplevel` (falling back to CWD outside a
//! git repo), so it is CWD-robust. The library functions take an explicit `root` so
//! tests are CWD-independent.

#![allow(clippy::indexing_slicing)] // grandfathered: pre-dates the rust-lint rules (AGENTS.md); remove when cleaned

mod crate_view;
mod no_std;
mod overlap;
mod shared_jobs;
mod source_reads;
mod step_keys;

pub(crate) use crate::worktree_gc::{automatic_cache_gc, automatic_landed_gc};

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use td_engine::allocation;

/// A refusal's text, or what an empty one stands for: its buffer refused.
fn error_text(message: &str) -> &str {
    if message.is_empty() {
        "buffer allocation refused"
    } else {
        message
    }
}

// ---------------------------------------------------------------------------
// shell `case` glob matcher: `*` matches any run INCLUDING `/` (case-glob, not
// filename-glob), `?` one char, `[...]` a class; `|` separates alternatives.
// ---------------------------------------------------------------------------

fn class_match(pat: &[u8], start: usize, ch: u8) -> Option<(bool, usize)> {
    let mut i = start + 1;
    let mut negate = false;
    if i < pat.len() && (pat[i] == b'!' || pat[i] == b'^') {
        negate = true;
        i += 1;
    }
    let mut matched = false;
    let mut first = true;
    while i < pat.len() {
        if pat[i] == b']' && !first {
            return Some((matched ^ negate, i + 1));
        }
        first = false;
        if i + 2 < pat.len() && pat[i + 1] == b'-' && pat[i + 2] != b']' {
            let (lo, hi) = (pat[i], pat[i + 2]);
            if ch >= lo && ch <= hi {
                matched = true;
            }
            i += 3;
        } else {
            if pat[i] == ch {
                matched = true;
            }
            i += 1;
        }
    }
    None // no closing `]` ⇒ caller treats `[` as a literal
}

fn glob_match(pat: &str, s: &str) -> bool {
    let pat = pat.as_bytes();
    let s = s.as_bytes();
    let mut p = 0usize;
    let mut c = 0usize;
    let mut star: Option<(usize, usize)> = None; // (pat idx after '*', s idx consumed)
    while c < s.len() {
        if p < pat.len() {
            match pat[p] {
                b'*' => {
                    p += 1;
                    star = Some((p, c));
                    continue;
                }
                b'?' => {
                    p += 1;
                    c += 1;
                    continue;
                }
                b'[' => {
                    if let Some((ok, np)) = class_match(pat, p, s[c]) {
                        if ok {
                            p = np;
                            c += 1;
                            continue;
                        }
                    } else if s[c] == b'[' {
                        p += 1;
                        c += 1;
                        continue;
                    }
                }
                ch => {
                    if ch == s[c] {
                        p += 1;
                        c += 1;
                        continue;
                    }
                }
            }
        }
        match star {
            Some((sp, sc)) => {
                p = sp;
                c = sc + 1;
                star = Some((sp, sc + 1));
            }
            None => return false,
        }
    }
    while p < pat.len() && pat[p] == b'*' {
        p += 1;
    }
    p == pat.len()
}

/// A `case` arm pattern: `|`-separated alternatives, any of which may match.
fn pattern_matches(alts: &str, s: &str) -> bool {
    alts.split('|').any(|a| glob_match(a, s))
}

/// The crates whose whole tree is a `local_source` seed of their own recipe
/// (applications/updates.md#td-mail-and-td-news): the name, when `p` lies anywhere beneath one. The
/// separator matters (`td-install-vm-tests/x` is not
/// `td-install-vm-test/x`), and a `..` names no path a recipe can stage.
fn local_source_crate(p: &str) -> Option<&'static str> {
    if p.contains("..") {
        return None;
    }
    ["td-cloud-fixture", "td-dmabuf-probe", "td-install-vm-test"]
        .into_iter()
        .find(|name| {
            p.strip_prefix(name)
                .is_some_and(|rest| rest.starts_with('/'))
        })
}

// ---------------------------------------------------------------------------
// Selection accumulator — insertion-ordered dedup (the shell `contains_word`).
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Selection {
    preflights: Vec<String>,
    targets: Vec<String>,
    notes: Vec<String>,
}

fn push_unique(v: &mut Vec<String>, x: &str) {
    if !v.iter().any(|e| e == x) {
        v.push(x.to_string());
    }
}

impl Selection {
    /// Cargo always checks formatting, even for a narrowed roster. Wait
    /// for that verdict before net-test regardless of changed-path order.
    fn preflight_steps(&self) -> impl Iterator<Item = &str> {
        let cargo = self.preflights.iter().any(|p| p == "cargo-test");
        let net = self.preflights.iter().any(|p| p == "net-test");
        self.preflights
            .iter()
            .map(String::as_str)
            .filter(|&p| p != "net-test")
            .chain((net && !cargo).then_some("format"))
            .chain(net.then_some("net-test"))
    }

    fn add_preflight(&mut self, x: &str) {
        push_unique(&mut self.preflights, x);
    }
    fn add_target(&mut self, x: &str) {
        push_unique(&mut self.targets, x);
    }
    fn add_note(&mut self, x: &str) {
        push_unique(&mut self.notes, x);
    }
}

// ---------------------------------------------------------------------------
// Gate registry access. The gates are compiled Rust (src/gate_defs/*.rs, the
// build.rs registry) — the old mk/gates sed extractors became direct registry
// reads: this binary IS the runner, so the diff mapping and the scheduler read
// the SAME table by construction.
// ---------------------------------------------------------------------------

/// Sorted absolute paths of `builder/src/gate_defs/*.rs` (one file per gate —
/// the paths the diff mapping routes on).
fn gate_files(root: &Path) -> Result<Vec<PathBuf>, String> {
    let dir = root.join("builder/src/gate_defs");
    // Errors are returned, not flattened away: the caller asserts every gate
    // file maps, so a listing that silently came back short is that assertion
    // passing over the files it did not see.
    let rd = std::fs::read_dir(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let mut v: Vec<PathBuf> = Vec::new();
    for e in rd {
        let p = e.map_err(|err| format!("{}: {err}", dir.display()))?.path();
        // Mirrors `builder/build.rs`'s skip: a dropping like `.005-x.rs` is a
        // `.rs` to `extension()` and is not a gate to the generator, so keeping
        // it here would red the self-test over a file nothing registers.
        let dotted = p
            .file_name()
            .is_some_and(|n| n.as_encoded_bytes().first() == Some(&b'.'));
        if p.extension().is_some_and(|x| x == "rs") && !dotted {
            v.push(p);
        }
    }
    v.sort();
    Ok(v)
}

/// The registry def whose file stem (`<NNN>-<gate>`) matches.
fn def_for_stem(stem: &str) -> Option<crate::gates::GateDef> {
    crate::gates::defs()
        .into_iter()
        .find(|(s, _)| *s == stem)
        .map(|(_, d)| d)
}

fn stem_of(file: &Path) -> Option<String> {
    file.file_stem()
        .and_then(|s| s.to_str())
        .map(str::to_string)
}

/// The gate target a def file maps to. Engine-only gates return None (the
/// check-engine smoke covers them — parity with the old extractor, which
/// scanned CHEAP/HEAVY/FAST/SYSTEM/PARKED and intentionally not ENGINE).
/// PARKED gates stay mapped: a parked gate (a human unhooked it pending a
/// tracked fix) remains an on-demand `td-builder check <gate>` target.
fn target_from_gate_file(file: &Path) -> Option<String> {
    let stem = stem_of(file)?;
    let def = def_for_stem(&stem)?;
    let mapped = def
        .pools
        .iter()
        .any(|p| !matches!(p, crate::gates::Pool::Engine));
    if mapped {
        Some(def.name.to_string())
    } else {
        None
    }
}

fn build_gates(_root: &Path) -> Vec<String> {
    crate::gates::defs()
        .into_iter()
        .filter(|(_, d)| d.build_gate)
        .map(|(_, d)| d.name.to_string())
        .collect()
}

/// Would a plain `td-builder check` (cheap+heavy gates + build-recipes) cover
/// `target`?
/// The pool question is gates.rs's (`pool_in_full_check`), not a local list.
fn default_check_covers_target(_root: &Path, target: &str) -> bool {
    if target == "check-fast" || target == "check" || target == "build-recipes" {
        return true;
    }
    crate::gates::defs().into_iter().any(|(_, d)| {
        d.name == target && d.pools.iter().any(|p| crate::gates::pool_in_full_check(*p))
    })
}

// ---------------------------------------------------------------------------
// Mapping helpers.
// ---------------------------------------------------------------------------

fn add_gate_file_targets(sel: &mut Selection, gate: &str) {
    sel.add_target(gate);
    // Gate defs are compiled Rust in the engine crate now: the AGENTS.md deny
    // lints are enforced by cargo clippy/test, so a gate-file edit runs the
    // engine smoke too — the old .mk fragments carried no Rust and needed none.
    sel.add_preflight("cargo-test");
    sel.add_target("check-engine");
}

fn add_build_gate_targets(root: &Path, sel: &mut Selection) {
    sel.add_target("build-recipes");
    for g in build_gates(root) {
        sel.add_target(&g);
    }
}

/// The engine sources a TARGET binary compiles in through a `#[path]` include,
/// and the full consumer list each one's note should name. Everything else
/// under `engine/src/` reaches only the two control-plane bins.
///
/// This is a DECLARATION, not the thing that adds a gate: `recipe-checks` is a
/// build gate, so `add_build_gate_targets` already selects it for every engine
/// source, target-included or not. What the table buys is that the set is
/// written down once — named in the router's note, pinned per entry by a test,
/// and re-asserted below independently of `recipe-checks` staying a build gate.
///
/// An entry whose consumer has not landed yet costs NOTHING, which follows from
/// the paragraph above rather than being a separate claim: `add_target` dedups
/// and `recipe-checks` is already selected for every engine source, so a table
/// path and a non-table path render the same target SET — only the order
/// differs. A `#[path]` include whose source is MISSING here is the direction
/// that matters.
///
/// Being in this table does NOT mean a target gate builds that consumer.
/// The host `net-test` preflight now compiles td-net and runs its differential
/// tests; no target/bootstrap gate embeds that external-dependency crate.
const TARGET_INCLUDED_ENGINE_SOURCES: &[(&str, &str)] = &[
    (
        "engine/src/principals.rs",
        "host and target-static td-firstboot canonical identity parsing and retained reservations",
    ),
    (
        "engine/src/render_node.rs",
        "target-static td-seatd and td-jail selection of the amdgpu render node",
    ),
    (
        "engine/src/workload_accounts.rs",
        "host and target-static td-firstboot's workload account ledger seeding and allocation (an application's at install, a sandbox's or workspace's, with a workspace's scratch tree), and its readers: td-login's workload accounts, target-static td-seatd's render group, target-static td-authd's emptying of that tree, target-static td-sandbox's sandbox names, intake socket and account homes, and the application policy td-busd, td-portal, td-jail, td-compositor, td-audio, td-authd and td-secret include",
    ),
    (
        "engine/src/workload_grants.rs",
        "host and target-static td-firstboot's workload grant table seeding, target-static td-authd's per-launch grant view publication and manifest writer, target-static td-jail's manifest admission and shared grant path validator, and td-agent's workspace refusals, which share its sensitive trees of the home",
    ),
    (
        "engine/src/ipc_namespace.rs",
        "target-static td-jail and host builder IPC isolation after mounting fresh procfs",
    ),
    (
        "engine/src/mount_identity.rs",
        "target-static td-jail's mountinfo identities and grant view admission, and target-static td-authd's grant view publication, one derivation for both",
    ),
    (
        "engine/src/sha256.rs",
        "td-builder, td-recipe-eval, target-static td-boot, td-update and td-install (its live installation's ESP kernel check), td-authd, td-secret and the td-tpm client it, td-firstboot, td-boot and td-install link, the td-firstboot recipe, host td-vm, td-compositor pointer reviews, Unifont importer and source checks, td-vt terminal corpus verifier and td-ui libvterm importer, and td-crypto's test-only ES256 oracle",
    ),
    (
        "engine/src/flathub_app.rs",
        "target-static td-authd's application-cache relay, target-static td-firstboot's allocation of a Flathub application's account, td-jail's Flathub admission and td-app's status writer, td-software's status reader, target-static td-sandbox's runtime names, and td-agent's workspace runtime names",
    ),
    (
        "engine/src/crc32.rs",
        "the shared xz decoder (td-builder and td-feed), the shared gzip decoder, target-static td-install and target-static td-boot (each through gpt.rs), target-static td-util's gzip applets, and td-png's chunk CRCs",
    ),
    (
        "td-alloc/src/lib.rs",
        "td-builder source extraction, raw inflate consumers, image decoders, UI picture fitting and td-update's native cache",
    ),
    (
        "td-calendar/src/gregorian.rs",
        "td-engine deployment dates in td-builder and td-net, and Gregorian date consumers including td-boot and td-update",
    ),
    (
        "td-inflate/src/gzip.rs",
        "td-builder source extraction, the bounded OSTree importer, target-static td-util's gunzip, zcat and tar -z, and td-png's image data (raw DEFLATE)",
    ),
    (
        "engine/src/gpt.rs",
        "target-static td-install and target-static td-boot's selector update, which finds the ESP with it; neither control-plane bin uses it",
    ),
    (
        "engine/src/cpio.rs",
        "td-recipe-eval's boot oracles, target-static td-install selector identity preparation and target-static td-boot's selector appendix; td-builder does not use it",
    ),
    (
        "engine/src/fat.rs",
        "target-static td-install, and td-boot's tests, which build ESP images with it; neither control-plane bin uses it",
    ),
];

/// ASCII double quote, as a BYTE and not as a char literal. Two shipped sites
/// here want a quote, so they share one name rather than each spelling it. It
/// dates from when `mod tests` REFUSED a quote char literal in the shipped
/// half of a file carrying a git query — this one does — and stays because a
/// byte is what both sites compare; `lex` neutralises that spelling now.
const DQUOTE: u8 = 0x22;

/// Crates whose source a RECIPE stages for a target build from a hand-written
/// file list, paired with that recipe. That list and the crate's `#[path]`
/// includes live in different files and nothing but the scan below relates
/// them: an include added without its `WriteFile` compiles under host cargo and
/// fails an hour later inside recipe-checks.
///
/// Every crate whose recipe stages a `.rs` file, not only the two that reach
/// `engine/src/` — the pair is what a `#[path]` include costs, and which TREE
/// the included file lives in has nothing to do with it.
/// `every_recipe_that_stages_rust_sources_is_in_the_roster` holds this to the
/// tree, so an entry cannot be quietly omitted.
const TARGET_STATIC_RECIPES: &[(&str, &str)] = &[
    ("td-audio/src", "recipes/src/recipes/td-audio.rs"),
    ("td-power/src", "recipes/src/recipes/td-audio.rs"),
    ("td-std/src", "recipes/src/recipes/td-audio.rs"),
    ("td-authd/src", "recipes/src/recipes/td-authd.rs"),
    ("td-std/src", "recipes/src/recipes/td-authd.rs"),
    ("td-boot/src", "recipes/src/recipes/td-boot.rs"),
    ("td-btrfs/src", "recipes/src/recipes/td-btrfs.rs"),
    ("td-btrfs-format/src", "recipes/src/recipes/td-btrfs.rs"),
    ("td-std/src", "recipes/src/recipes/td-btrfs.rs"),
    ("td-busd/src", "recipes/src/recipes/td-busd.rs"),
    ("td-compositor/src", "recipes/src/recipes/td-compositor.rs"),
    (
        "td-dmabuf-probe/src",
        "recipes/src/recipes/td-dmabuf-probe.rs",
    ),
    ("td-firstboot/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-init/src", "recipes/src/recipes/td-init.rs"),
    ("td-install/src", "recipes/src/recipes/td-install.rs"),
    (
        "td-install-consent/src",
        "recipes/src/recipes/td-install.rs",
    ),
    ("td-install-consent/src", "recipes/src/recipes/td-authd.rs"),
    (
        "td-install-consent/src",
        "recipes/src/recipes/td-install-vm-test.rs",
    ),
    ("td-install-plan/src", "recipes/src/recipes/td-install.rs"),
    (
        "td-install-plan/src",
        "recipes/src/recipes/td-install-vm-test.rs",
    ),
    ("td-json/src", "recipes/src/recipes/td-install.rs"),
    ("td-json/src", "recipes/src/recipes/td-boot.rs"),
    ("td-luks/src", "recipes/src/recipes/td-install.rs"),
    ("td-luks/src", "recipes/src/recipes/td-boot.rs"),
    ("td-protector/src", "recipes/src/recipes/td-install.rs"),
    ("td-protector/src", "recipes/src/recipes/td-boot.rs"),
    (
        "td-install-vm-test/src",
        "recipes/src/recipes/td-install-vm-test.rs",
    ),
    ("td-jail/src", "recipes/src/recipes/td-jail.rs"),
    ("td-std/src", "recipes/src/recipes/td-jail.rs"),
    ("td-kexec/src", "recipes/src/recipes/td-kexec.rs"),
    ("td-link/src", "recipes/src/recipes/td-link.rs"),
    ("td-login/src", "recipes/src/recipes/td-login.rs"),
    ("td-luks/src", "recipes/src/recipes/td-luks.rs"),
    ("td-luks/bin", "recipes/src/recipes/td-luks.rs"),
    ("td-fido/src", "recipes/src/recipes/td-luks.rs"),
    ("td-json/src", "recipes/src/recipes/td-luks.rs"),
    ("td-encoding/src", "recipes/src/recipes/td-luks.rs"),
    ("td-json/src", "recipes/src/recipes/td-install-vm-test.rs"),
    ("td-std/src", "recipes/src/recipes/td-install-vm-test.rs"),
    ("td-std/src", "recipes/src/recipes/td-luks.rs"),
    ("td-std/src", "recipes/src/recipes/td-boot.rs"),
    ("td-std/src", "recipes/src/recipes/td-install.rs"),
    ("td-netd/src", "recipes/src/recipes/td-netd.rs"),
    ("td-secret/src", "recipes/src/recipes/td-secret.rs"),
    ("td-fido/src", "recipes/src/recipes/td-secret.rs"),
    ("td-fido/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-encoding/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-std/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-encoding/src", "recipes/src/recipes/td-boot.rs"),
    ("td-encoding/src", "recipes/src/recipes/td-install.rs"),
    ("td-fido/src", "recipes/src/recipes/td-boot.rs"),
    ("td-fido/src", "recipes/src/recipes/td-install.rs"),
    ("td-tpm/src", "recipes/src/recipes/td-secret.rs"),
    ("td-tpm/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-kvm-node/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-alloc/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-calendar/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-civil/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-json/src", "recipes/src/recipes/td-firstboot.rs"),
    ("td-tpm/src", "recipes/src/recipes/td-boot.rs"),
    ("td-tpm/src", "recipes/src/recipes/td-install.rs"),
    (
        "recipes/src/fixtures",
        "recipes/src/recipes/td-secret-vm-test.rs",
    ),
    (
        "recipes/src/fixtures",
        "recipes/src/recipes/td-photo-test.rs",
    ),
    (
        "recipes/src/fixtures",
        "recipes/src/recipes/td-forge-test.rs",
    ),
    ("recipes/src/probes", "recipes/src/recipes/td-link-test.rs"),
    ("td-profiler/src", "recipes/src/recipes/td-profiler.rs"),
    ("td-power/src", "recipes/src/recipes/td-profiler.rs"),
    ("td-seatd/src", "recipes/src/recipes/td-seatd.rs"),
    ("td-power/src", "recipes/src/recipes/td-seatd.rs"),
    ("td-kvm-node/src", "recipes/src/recipes/td-seatd.rs"),
    ("td-std/src", "recipes/src/recipes/td-seatd.rs"),
    ("td-vm-guest/src", "recipes/src/recipes/td-vm-guest.rs"),
    ("td-update/src", "recipes/src/recipes/td-update.rs"),
    ("td-std/src", "recipes/src/recipes/td-update.rs"),
    ("td-sh/src", "recipes/src/recipes/td-sh.rs"),
    ("td-sh-syntax/src", "recipes/src/recipes/td-sh.rs"),
    ("td-std/src", "recipes/src/recipes/td-sh.rs"),
    ("td-svc/src", "recipes/src/recipes/td-svc.rs"),
    ("td-std/src", "recipes/src/recipes/td-svc.rs"),
    ("td-svc-model/src", "recipes/src/recipes/td-authd.rs"),
    ("td-svc-model/src", "recipes/src/recipes/td-busd.rs"),
    ("td-svc-model/src", "recipes/src/recipes/td-login.rs"),
    ("td-svc-model/src", "recipes/src/recipes/td-util.rs"),
    ("td-svc-model/src", "recipes/src/recipes/td-svc.rs"),
    ("td-txt/src", "recipes/src/recipes/td-txt.rs"),
    ("td-txt-model/src", "recipes/src/recipes/td-txt.rs"),
    ("td-regex/src", "recipes/src/recipes/td-txt.rs"),
    ("td-std/src", "recipes/src/recipes/td-txt.rs"),
    ("td-util-model/src", "recipes/src/recipes/td-util.rs"),
    ("td-util/src", "recipes/src/recipes/td-util.rs"),
    ("td-primitives/src", "recipes/src/recipes/td-util.rs"),
    ("td-civil-std/src", "recipes/src/recipes/td-util.rs"),
    ("td-std/src", "recipes/src/recipes/td-util.rs"),
    ("td-std/src", "recipes/src/recipes/td-compositor.rs"),
    ("td-std/src", "recipes/src/recipes/vm-fixture-runners.rs"),
];

/// Where a `#[path]` include resolves to in a recipe's STAGED tree.
///
/// `#[path]` is relative to the including file's own directory, and these
/// crates put every include in `<crate>/src/main.rs`, so the include is walked
/// against the crate's src dir: `td-install/src` + `../../engine/src/gpt.rs`
/// gives `engine/src/gpt.rs`, which a recipe must stage at
/// `{src}/engine/src/gpt.rs` for the RELATIVE include to resolve at all.
///
/// `None` if the walk climbs above the repository root, which is not a path any
/// recipe can stage.
fn staged_destination(src_dir: &str, included: &str) -> Option<String> {
    let mut parts: Vec<&str> = src_dir.split('/').filter(|p| !p.is_empty()).collect();
    for part in included.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(format!("{{src}}/{}", parts.join("/")))
}

/// `path` relative to the repository root, with `/` separators.
fn repo_relative(root: &Path, path: &Path) -> Option<String> {
    Some(
        path.strip_prefix(root)
            .ok()?
            .to_string_lossy()
            .replace('\\', "/"),
    )
}

/// The DIRECTORY holding `path`, relative to the repository root. `#[path]`
/// resolves against the including file's own directory, so this is what an
/// include is walked from.
fn repo_relative_dir(root: &Path, path: &Path) -> Option<String> {
    repo_relative(root, path.parent()?)
}

/// Every `#[path = "…"]` in `text`, each paired with whether its item is gated
/// on `cfg(test)`.
///
/// The gate may sit on either side of the `#[path]` — attributes on one item
/// are unordered — so the whole contiguous run of attribute lines around it is
/// read, not just the line before.
fn path_includes(text: &str) -> Vec<(String, bool)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    for (i, line) in lines.iter().enumerate() {
        let Some(rest) = line.split_once("#[path = \"").map(|(_, r)| r) else {
            continue;
        };
        let Some((included, _)) = rest.split_once(DQUOTE as char) else {
            continue;
        };
        let attr_run = |range: &mut dyn Iterator<Item = usize>| {
            let mut gated = false;
            for j in range {
                let Some(l) = lines.get(j).map(|l| l.trim()) else {
                    break;
                };
                if !l.starts_with("#[") {
                    break;
                }
                gated |= l.contains("cfg(test)");
            }
            gated
        };
        let gated =
            attr_run(&mut (0..i).rev()) || attr_run(&mut (i.saturating_add(1)..lines.len()));
        out.push((included.to_string(), gated));
    }
    out
}

/// Every `.rs` under `dir`, recursively. A non-recursive read would never look
/// inside a `src/<dir>/mod.rs`.
fn collect_rs_recursive(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }
}

/// `text` with `//` line comments removed, so a source scan sees CODE.
///
/// The scans below look for `#[path]` includes and staged paths, and the
/// files they scan are the files most likely to DISCUSS those paths: a
/// recipe's prose names the files its staging is for, and naming them there
/// is worth more than the scan's convenience.
///
/// A `//` inside a STRING LITERAL is not a comment, and cutting there would
/// discard the rest of a real line — `let u = "http://x"; mod staged;`
/// would strip the declaration and hide it from the scan. So a cut only happens
/// where the quotes before it are balanced. That is a heuristic and not a lexer
/// (it knows nothing of escapes or raw strings), which is sound in the
/// conservative direction: an unbalanced count means NO cut, so the scan sees
/// MORE text rather than less, and the failure mode is a false positive that
/// someone must look at rather than a token that slipped past.
///
/// Line comments only. A `/* */` between two tokens would defeat it, which is
/// why the scanned set is small and hand-written rather than a glob.
///
/// `mod tests` carries a SECOND stripper, `strip_comments`, and the two are
/// deliberately not one. That one also cuts block comments and so must carry
/// depth ACROSS lines, which desynchronises on a hashed raw string — the git
/// query scan reads `lex` rather than either of them for that reason. The
/// files THIS scan reads are full of them, and a desync here fails the other
/// way: text mis-stripped is a token that slipped past.
pub(crate) fn strip_line_comments(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for line in text.lines() {
        let mut quotes = 0usize;
        let mut cut = None;
        let bytes = line.as_bytes();
        for (i, byte) in bytes.iter().enumerate() {
            if *byte == DQUOTE {
                quotes = quotes.saturating_add(1);
            } else if quotes.is_multiple_of(2)
                && *byte == b'/'
                && bytes.get(i.saturating_add(1)) == Some(&b'/')
            {
                cut = Some(i);
                break;
            }
        }
        match cut {
            Some(at) => out.push_str(line.get(..at).unwrap_or_default()),
            None => out.push_str(line),
        }
        out.push('\n');
    }
    out
}

/// The consumer list for a target-included engine source, or `None` for an
/// engine source that reaches only the control-plane bins.
fn target_included_consumers(p: &str) -> Option<&'static str> {
    TARGET_INCLUDED_ENGINE_SOURCES
        .iter()
        .find_map(|&(src, consumers)| (src == p).then_some(consumers))
}

// The recipe graph's consumers of a pinned input: the recipe-owned checks,
// which build and check every recipe that reads it. The per-rung gates of the
// stage0 ladder (#397) and its x86_64 toolchain gates were deleted with it.
fn add_chain_targets(sel: &mut Selection) {
    sel.add_target("recipe-checks");
}

/// Paths the stage0 ladder's deletion removed: its gate defs, the pinned
/// bootstrap root, the toolchain locks and their resolver, and the shell
/// drivers its gates had already absorbed. Only a deleting diff names them.
const LADDER_TOMBSTONES: &str = "builder/src/gate_defs/360-bootstrap-seed.rs|\
builder/src/gate_defs/364-bootstrap-mes.rs|\
builder/src/gate_defs/414-bootstrap-x86_64-toolchain-store-native.rs|\
builder/src/gate_defs/414-toolchain-input-addressed.rs|\
builder/src/gate_defs/418-toolchain-x86_64-input-addressed.rs|\
builder/src/gate_defs/422-bootstrap-x86_64-native-gcc-store-native.rs|\
builder/src/gate_defs/426-bootstrap-x86_64-self-gcc-store-native.rs|\
seed/bootstrap-root.txt|seed/patches/*|seed/stage0/*|\
tests/td-toolchain.lock|tests/td-toolchain-x86_64.lock|tests/td-toolchain-x86_64-native.lock|\
tools/resolve-toolchain.sh|tests/toolchain-input-addressed.sh|\
tests/toolchain-x86_64-input-addressed.sh|tests/bootstrap-x86_64-native-gcc-store-native.sh|\
tests/bootstrap-x86_64-self-gcc-store-native.sh|tests/bootstrap-x86_64-toolchain-store-native.sh|\
tests/x86_64-cross-fns.sh|tests/x86_64-subst-lib.sh";

// ---------------------------------------------------------------------------
// map_path — the `case` ladder, arm-for-arm with the shell (first match wins).
// ---------------------------------------------------------------------------

fn map_path(root: &Path, roster: &Result<Vec<GateCrate>, String>, p: &str, sel: &mut Selection) {
    // Ignored local metadata. `target/*` is the shared workspace build dir
    // (builder/recipes/engine); `*` crosses `/`, so this covers target/release/…
    if pattern_matches(".claude/*|.td-build-cache/*|target/*", p) {
        return;
    }

    // Local-source staging omits DESIGN.md at every depth. A design consumed
    // by tests needs explicit routing, as the profiler contract has below;
    // such checks are independent of source pins.
    if Path::new(p)
        .file_name()
        .is_some_and(|name| name == "DESIGN.md")
        && p != "td-profiler/DESIGN.md"
    {
        return;
    }

    if pattern_matches(
        "check.sh|builder/build.rs|builder/src/gates.rs|builder/src/check_loop.rs",
        p,
    ) {
        // The loop spine used to escalate to the FULL loop; it now validates on
        // the whole behavioral tier (which exercises the runner/prelude end to
        // end over every gate) + the engine unit tests (the ~10-min per-PR budget, human
        // 2026-07-04).
        sel.add_preflight("shell-syntax");
        sel.add_preflight("cargo-test");
        // `check` already contains the cargo-test GATE (Pool::Heavy) — no
        // explicit target, or spine diffs would run the engine suite twice.
        sel.add_target("check");
        sel.add_note(&format!(
            "{p} touches the loop spine: validated by the full check (the runner runs \
             itself over every gate)."
        ));
        return;
    }

    // The stage0 ladder's tombstones: what their deletion can break is what read
    // them, the planners and builder suites and the recipe graph.
    if pattern_matches(LADDER_TOMBSTONES, p) {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("cargo-test");
        sel.add_target("recipe-rs");
        add_build_gate_targets(root, sel);
        add_chain_targets(sel);
        return;
    }

    if glob_match("builder/src/gate_defs/*.rs", p) {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("affected-self-test");
        let abs = root.join(p);
        if abs.is_file() {
            match target_from_gate_file(&abs) {
                Some(gate) if !gate.is_empty() => add_gate_file_targets(sel, &gate),
                _ => {
                    sel.add_target("check");
                    sel.add_note(&format!(
                        "{p} does not register a gate target — running the full check."
                    ));
                }
            }
        } else {
            sel.add_target("check");
            sel.add_note(&format!(
                "{p} was deleted; affected-checks cannot infer the removed gate target — \
                 running the full check (a stale reference to the gate reds there)."
            ));
        }
        return;
    }

    // Tombstones for the shell the native store bodies replaced (#318 axis 3):
    // the DELETING diff still routes to the gates that absorbed the logic
    // (a deleted path has no file to introspect, so map it explicitly).
    if p == "tests/store-subject.sh" {
        for g in [
            "store-register",
            "store-gc",
            "store-verify",
            "store-gc-sweep",
            "store-add-referenced",
            "store-backend",
        ] {
            sel.add_target(g);
        }
        return;
    }
    if p == "tests/store-ns.sh" {
        sel.add_target("store-ns");
        return;
    }

    // Native (typed-Rust) gate BODIES (#318 axis 3): a body change must run the
    // native gates it implements (the former tests/store-*.sh / gate script
    // mapping), plus the engine smoke for the shared helpers.
    if p == "builder/src/gate_bodies.rs" {
        sel.add_preflight("cargo-test");
        sel.add_target("check-engine");
        sel.add_target("stage0-cold-start");
        for g in [
            "store-add",
            "store-add-tree",
            "store-register",
            "store-gc",
            "store-gc-sweep",
            "store-add-referenced",
            "store-verify",
            "store-backend",
            "store-ns",
            "recipe-rs",
            "recipe-checks",
            "store-native-profile",
            "sandbox-hardening",
        ] {
            sel.add_target(g);
        }
        return;
    }

    if HOST_ONLY_ENGINE_SOURCES.contains(&p) {
        // Host-side branch tooling that lives in the engine crate but is not
        // the engine: reachable only from its own subcommand, and reading
        // nothing a recipe, a store operation or a sandbox touches. The
        // from-source rungs therefore cannot observe a change here, so the
        // ~2-min smoke (which still compiles it into td-builder) is the whole
        // behavioural signal and the full check is not owed.
        sel.add_preflight("cargo-test");
        sel.add_target("check-engine");
        sel.add_note(&format!(
            "{p} is host-side branch tooling, not the build engine: the check-engine smoke covers it and the from-source rungs cannot reach it (they never invoke its subcommand)."
        ));
        return;
    }

    if pattern_matches("builder/Cargo.toml|builder/src/*", p) {
        // The ~2-min check-engine SMOKE tier (cargo-test: compile + unit tests) is
        // the FAST signal, but the engine is what the from-source rungs exercise, so
        // it also takes the whole behavioral tier. It used to stop at the smoke tier
        // because the daily backstop supplied the from-source coverage eventually;
        // with that gone, stopping here would leave the engine's own deep coverage
        // with no runner at all.
        sel.add_preflight("cargo-test");
        sel.add_target("check-engine");
        sel.add_target("check");
        sel.add_note(&format!(
            "{p} is the td-builder build engine: the ~2-min check-engine smoke (compile + unit tests) is the fast signal; the from-source build coverage is the full check (DESIGN §7.2)."
        ));
        return;
    }

    // Only the allocation guard reads the debt inventory, and the cargo-test
    // preflight runs the guard before any cargo command. It lives outside
    // every staged crate tree, so no recipe key holds it, and no build step,
    // build script or test opens it: it selects no crate legs
    // (`changed_roster_crates`) and no recipe check (`check_scope`).
    if crate::allocation_guard::is_record(p) {
        sel.add_preflight("cargo-test");
        sel.add_note(
            "the allocation debt inventory is read by the allocation guard alone: the \
             cargo-test preflight runs it",
        );
        return;
    }

    if matches!(
        p,
        "td-inflate/src/gzip.rs" | "td-alloc/src/lib.rs" | "td-calendar/src/gregorian.rs"
    ) {
        sel.add_preflight("cargo-test");
        sel.add_preflight("net-test");
        // engine/ is staged into the td-net seed, but that is re-derived LIVE
        // from the checkout on every run (re #469 local-source-roster split) —
        // this edit selects no local-source preflight; only a declaration
        // change (recipes/*) would.
        sel.add_target("check-engine");
        sel.add_target("check");
        // td-util `#[path]`-includes it, so the gate that builds that target
        // crate is selected as for any other target-included source.
        sel.add_target("recipe-checks");
        sel.add_note(&format!(
            "{p} is shared by {}: check-engine is the fast signal, recipe-checks builds the target crate, and the full check exercises the from-source consumer.",
            target_included_consumers(p).unwrap_or("td-builder source extraction")
        ));
        return;
    }

    // td-inflate's encoder: td-net builds the td-inflate library it is part
    // of, and target-static td-util, td-png and td-compositor mount it.
    if p == "td-inflate/src/deflate.rs" {
        sel.add_preflight("cargo-test");
        sel.add_preflight("net-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        sel.add_note(
            "td-inflate/src/deflate.rs is td's DEFLATE encoder, built into td-net \
             and mounted by target-static td-util's gzip, td-png and td-compositor: \
             recipe-checks builds the target crates and the full check exercises them.",
        );
        return;
    }

    // The shared std-only engine lib and its wire fixtures, plus the
    // workspace-root manifest/lock. The engine compiles INTO td-builder (build
    // engine -> check-engine), td-recipe-eval (recipe surface -> recipe-rs +
    // package build gates), and td-net (host preflight), and the fixtures
    // determine its tests. Route their UNION conservatively.
    // builder/Cargo.lock and recipes/Cargo.lock are tombstones for the
    // workspace-root lock.
    if pattern_matches(
        "engine/Cargo.toml|engine/src/*|engine/tests/*|Cargo.toml|Cargo.lock|builder/Cargo.lock|recipes/Cargo.lock",
        p,
    ) {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("cargo-test");
        if pattern_matches("engine/Cargo.toml|engine/src/*|engine/tests/*", p) {
            sel.add_preflight("net-test");
            // `engine/` is staged into td-net's seed (the `td-net` recipe's
            // local-source trees, pinned by the catalog test
            // `local_source_trees_are_staged_by_basename_and_routed_by_the_builder`),
            // but that identity is re-derived LIVE from the checkout on every run
            // (re #469 local-source-roster split) — an edit here selects no
            // local-source preflight.
        }
        sel.add_target("check-engine");
        sel.add_target("recipe-rs");
        let consumers = if let Some(consumers) = target_included_consumers(p) {
            // Redundant TODAY — `add_build_gate_targets` below adds recipe-checks
            // for every engine source, because it is a build gate. Stated anyway:
            // a target-included source needs the gate that BUILDS the target
            // crate, and that requirement should not rest on recipe-checks
            // happening to stay in the build-gate set.
            sel.add_target("recipe-checks");
            consumers
        } else {
            "td-builder, td-recipe-eval, and td-net"
        };
        add_build_gate_targets(root, sel);
        if pattern_matches("engine/tests/*", p) {
            sel.add_note(&format!(
                "{p} is a td-engine test input: cargo-test and check-engine exercise it directly, while recipe-rs and the package build gates cover the shared engine consumers."
            ));
        } else {
            sel.add_note(&format!(
                "{p} is shared engine/workspace code compiled into {consumers}: validated by check-engine (compile + unit tests) and the recipe/package build gates."
            ));
        }
        return;
    }

    if p == "recipes/src/source_pins.rs" {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("cargo-test");
        sel.add_target("recipe-rs");
        add_build_gate_targets(root, sel);
        add_chain_targets(sel);
        return;
    }

    // Tombstones for the deleted external source-pin side table. These paths
    // exist only in the branch diff that removes them; the live owner is
    // recipes/src/source_pins.rs.
    if pattern_matches("seed/sources/*.lock", p) {
        sel.add_preflight("shell-syntax");
        sel.add_target("recipe-rs");
        add_build_gate_targets(root, sel);
        add_chain_targets(sel);
        return;
    }

    // Tombstone for the deleted recipe emit wrapper. The live path invokes
    // td-recipe-eval directly; this path exists only in branch diffs that
    // remove the legacy shell wrapper.
    if p == "tests/recipe-emit.sh" {
        sel.add_preflight("shell-syntax");
        return;
    }

    // .cargo/config.toml declares the `runner` every cargo TEST binary is
    // executed through (builder/src/run_capped.rs), so an edit changes the
    // memory ceiling every test in the tree runs under, and a broken edit
    // leaves them uncapped. The cargo-test preflight is the direct check: its
    // attestation reds when the runner does not apply.
    //
    // recipe-rs too, and not for symmetry: the preflight's 36 commands are all
    // host-gnu, while `recipe_rs` runs `cargo test --target
    // x86_64-unknown-linux-musl --manifest-path recipes/Cargo.toml` from the
    // repo root (gate_bodies.rs), so it is the only tier that exercises the
    // MUSL runner entry. Without it a typo confined to that entry passes the
    // preflight and dies in the full check.
    if p == ".cargo/config.toml" {
        sel.add_preflight("cargo-test");
        sel.add_preflight("start-bootstrap");
        sel.add_target("recipe-rs");
        return;
    }

    // seed/seed-digests.txt — the compiled seed-digest table (re #469),
    // include_str!-compiled into BOTH planners (td-recipe-eval's
    // seed_digests.rs and td-builder's auto_seed_provenance). The
    // digest-coverage unit tests in both crates are the direct check
    // (cargo-test); a row change shifts what the planners ADMIT, so the
    // recipe self-consistency and package build gates run too. Local sources
    // are NOT in this table (re #469 local-source-roster split; see
    // seed/local-source-roster.txt below) — every row here is a fetched or
    // host-generated pin, which needs a warm-cache `seed-digests` run to
    // check directly.
    if p == "seed/seed-digests.txt" {
        sel.add_preflight("cargo-test");
        sel.add_target("recipe-rs");
        add_build_gate_targets(root, sel);
        return;
    }

    // seed/local-source-roster.txt — the compiled, DECLARATION-ONLY local-source
    // roster (re #469 local-source-roster split): key, main path, and sibling
    // `local_source_trees`, include_str!-compiled into both planners. No content
    // hash lives here, so it changes only when a recipe adds, removes, or renames
    // a `local_source`/`local_source_trees` declaration — an edit inside a staged
    // tree does not move a row and so must NOT select this preflight (that is the
    // whole point of the split: see `recipes/*` below, where a catalog edit that
    // touches this DOES route here). A row change shifts what BOTH planners admit
    // for that key (found in review: this arm omitted the build gates the sibling
    // seed-digests.txt/recipes/* arms both run for exactly the same reason).
    if p == "seed/local-source-roster.txt" {
        sel.add_preflight("cargo-test");
        sel.add_preflight("local-source-roster");
        sel.add_target("recipe-rs");
        add_build_gate_targets(root, sel);
        return;
    }

    if pattern_matches(
        "recipes/*|recipes/src/*|recipes/Cargo.toml|tests/recipe-eval-tool.sh",
        p,
    ) {
        // The td-recipe crate IS the package + system-spec surface (boa/TS retired).
        // It feeds the build path (the gates emit via td-recipe-eval) — so a
        // catalog change can affect ANY built package. Run recipe-rs (self-consistency
        // + manifest sync) and the package build gates. (spec-diff retired with the
        // museum tier; the guix-dependence census retired with the guix-oracle gates.)
        sel.add_preflight("shell-syntax");
        sel.add_preflight("cargo-test");
        // A catalog edit can add, retarget, or drop a `local_source`/
        // `local_source_trees` declaration, which moves a
        // seed/local-source-roster.txt row (re #469 local-source-roster split) —
        // unlike an edit INSIDE a staged tree, which must not select this.
        sel.add_preflight("local-source-roster");
        sel.add_target("recipe-rs");
        if glob_match("recipes/src/recipes/*.rs", p) {
            sel.add_target("recipe-checks");
        }
        add_build_gate_targets(root, sel);
        return;
    }

    if p == "tests/recipe-checks.sh" {
        sel.add_target("recipe-checks");
        return;
    }

    if pattern_matches("net/*|net/src/*|net/Cargo.toml|net/Cargo.lock", p) {
        if p == "net/src/infra/syntax.rs" {
            sel.add_preflight("cargo-test");
        }
        // td-net. It holds the host-PREP warm that feeds the
        // recipe-graph consumers (`warm sources`) → the chain targets
        // (former feed coverage); AND, since the old fetch/* rule mapped to the broad
        // behavioral tier, a net-only change keeps that too — without it such a diff
        // would run nothing while waiving the full check. The union of BOTH former
        // rules. The host net-test preflight compiles and tests td-net. The target
        // builds it too, as the `td-net` recipe's local source with its sibling trees
        // staged beside it (applications/updates.md#td-mail-and-td-news), but that identity is
        // re-derived LIVE from the checkout by both td-recipe-eval and td-builder on
        // every run (re #469 local-source-roster split) — an edit here selects no
        // local-source preflight.
        sel.add_preflight("net-test");
        sel.add_target("check");
        add_chain_targets(sel);
        return;
    }

    // A tombstone: the hand-run mirror manifest and its Guix-era generator.
    // Nothing in the tree read it (td-feed warms from compiled pins), so a
    // deleting diff needs only the preflights that would see a reader.
    if p == "tests/td-feed.index" {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("cargo-test");
        return;
    }

    // Tombstones of the build phase: tests/build-recipes.sh and its helper
    // tests/cache-lib.sh became gate_bodies.rs's build-recipes body and
    // PlacedStage0, and tests/stage0-builder.sh became builder/src/stage0.rs
    // (`td-builder stage0-place`, re #469). A diff touching them still routes
    // to the build gates that consume the placement.
    if pattern_matches(
        "tests/build-recipes.sh|tests/cache-lib.sh|tests/stage0-builder.sh",
        p,
    ) {
        sel.add_preflight("shell-syntax");
        add_build_gate_targets(root, sel);
        return;
    }

    // Tombstone (#460): the shell body became the native gate_bodies::sandbox_hardening;
    // the deleting diff still routes to the gate that absorbed the logic.
    if p == "tests/sandbox-hardening.sh" {
        sel.add_target("sandbox-hardening");
        return;
    }

    // Tombstones for the deleted shell recipe-graph compatibility helpers. The
    // deleting diff maps to the current Rust recipe-graph consumers.
    if pattern_matches(
        "tests/bootstrap-chain.sh|tests/ladder-lib.sh|tests/chain-cache.sh|tests/chain-cache-lib.sh|tests/repro-lib.sh",
        p,
    ) {
        add_chain_targets(sel);
        return;
    }

    // Tombstone (#460): the shell body became the native gate_bodies::store_native_profile;
    // the deleting diff still routes to the gate that absorbed the logic.
    if p == "tests/store-native-profile.sh" {
        sel.add_target("store-native-profile");
        return;
    }

    if p == "tests/heal-revert.sh" {
        // The heal primitive's behavioral test — git is absent from the loop
        // sandbox, so it is not a gate at all; the dev host runs it directly.
        sel.add_preflight("shell-syntax");
        sel.add_preflight("heal-revert");
        return;
    }

    // Tombstones for the deleted SEED-build resolver behavioral tests: the
    // resolvers (tools/provision-{rust,cc}.sh + tools/bootstrap-td-builder.sh)
    // were ported into builder/src/stage0.rs (`td-builder provision-{rust,cc}`
    // / `stage0-place`, re #469), unit-tested there via cargo-test; the shell
    // tests' gates had already retired with the guix-invoking gates. These
    // paths exist only in deleting diffs. (The deleted tools/*.sh route
    // through the tools arm below.)
    if pattern_matches("tests/provision-rust.sh|tests/provision-cc.sh", p) {
        sel.add_preflight("cargo-test");
        return;
    }
    if p == "ci/revert-suspect.sh" {
        // Editing the heal primitive runs its behavioral test (the dev host has git).
        sel.add_preflight("shell-syntax");
        sel.add_preflight("heal-revert");
        return;
    }
    if pattern_matches("ci/*.sh|tools/*.sh", p) {
        sel.add_preflight("shell-syntax");
        return;
    }

    // The repository-root entry points and the preflight fragment they
    // source, plus the test that drives them. `build-vm`, `build-iso`,
    // `build-server-image`, `test-iso`, `publish` and `host-preflight.sh` route here
    // rather than to the generic shell arm because `start-bootstrap` is what
    // actually proves them: sh -n would accept a `build-vm` that had
    // quietly stopped running the preflight.
    if p == "start"
        || p == "build-vm"
        || p == "build-iso"
        || p == "build-server-image"
        || p == "test-iso"
        || p == "publish"
        || p == "host-preflight.sh"
        || p == "tests/start.sh"
    {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("start-bootstrap");
        return;
    }

    // The forge's landing policy: td-forge's tests parse this very file.
    if p == "auto-land.policy" {
        sel.add_preflight("cargo-test");
        return;
    }

    // The font and install entry points and the test that drives them
    // through fake tools: they bootstrap the runner and exec `td-builder
    // install-fonts` or `install-apps`, whose own logic the builder's cargo
    // tests cover.
    if p == "install-fonts" || p == "install-apps" || p == "tests/host-run.sh" {
        sel.add_preflight("shell-syntax");
        sel.add_preflight("host-run-entry");
        return;
    }

    // Unlike generic prose, the profiler design is its normative runtime and
    // evidence contract. Route it before the docs waiver so an amendment runs
    // both the host parser/boundedness tests and target image integration.
    if p == "td-profiler/DESIGN.md" {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    if pattern_matches("*.md|.gitignore", p) {
        // A retained document inside a local-source tree (engine/, td-boot/, or a
        // lone local-source crate — applications/updates.md#td-mail-and-td-news) still enters that
        // seed's staged bytes, but its identity is re-derived LIVE from the checkout on every run
        // (re #469 local-source-roster split), so there is no committed row for the edit to move
        // and no preflight it needs to select.
        return; // docs — no checks
    }

    // td's license and the third-party texts THIRD-PARTY.md names: read by
    // people, staged by no recipe and read by no check. COPYING is the GPL
    // text the MIT relicense moved into LICENSES/; a diff spanning that move
    // still names it.
    if pattern_matches("LICENSE|LICENSES/*|COPYING", p) {
        return;
    }

    // td-fs's real-bounded-file rule began as td-boot's `realfile.rs`, and
    // the host-side td-net `#[path]`-includes it and its replace. The td-boot
    // rule below compiles no net, and no gate builds td-net from source: the
    // WARM does, which is a chain target. So td-fs takes the chain targets
    // too, or a change here that breaks only td-net runs nothing. td-fs is
    // also the crate the cargo-built programs depend on, whose checks are a
    // subset of these.
    if p.starts_with("td-fs/") && !p.contains("..") {
        sel.add_preflight("cargo-test");
        // td-net's own suite: its feed writes through td-fs's
        // replace, and the chain targets only compile it.
        sel.add_preflight("net-test");
        // td-fs is staged into td-net's seed, but that identity is re-derived
        // LIVE from the checkout (re #469 local-source-roster split) — no
        // local-source preflight to select.
        sel.add_target("check");
        sel.add_target("recipe-checks");
        add_chain_targets(sel);
        return;
    }

    // td-net's TLS and signatures: the crate's own suite cannot see a provider
    // or key-file break, and td-net is built by the chain targets, as for td-fs.
    if p.starts_with("td-primitives/") && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_preflight("net-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        add_chain_targets(sel);
        return;
    }

    // td-net's rustls provider over td-primitives, and the fixtures td-net's
    // fetch and OpenPGP tests share with it: as for td-primitives, td-net's
    // own suite and the chain targets that build it.
    if p.starts_with("td-tls-provider/") && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_preflight("net-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        add_chain_targets(sel);
        return;
    }

    // td-net's HTTP and local fetch codecs: their own suites cannot see a
    // transport a codec breaks, so td-net's suite runs too, and as for
    // td-tls-provider the chain targets that build td-net.
    if (p.starts_with("td-h1/") || p.starts_with("td-h2/") || p.starts_with("td-fetch-protocol/"))
        && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        sel.add_preflight("net-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        add_chain_targets(sel);
        return;
    }

    // The target guest crates compile offline in the cargo-test preflight. Their
    // sources are embedded into target-static recipes, whose link/behavior tests
    // live in the recipe-owned checks.
    if pattern_matches(
        "td-kexec/*|td-kexec/src/*|td-kexec/Cargo.toml|td-kexec/Cargo.lock|td-boot/*|td-boot/src/*|td-boot/Cargo.toml|td-boot/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-btrfs is target-static like td-kexec: host cargo holds its unit and
    // round-trip tests, and td-btrfs-test formats, checks and restores a
    // volume with the shipped binary.
    if pattern_matches(
        "td-btrfs/*|td-btrfs/src/*|td-btrfs-format/*|td-btrfs-format/src/*|td-btrfs/Cargo.toml|td-btrfs/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-jail is target-static like td-kexec, and its recipe test is the
    // functional unprivileged namespace/PID-1 probe. Host cargo holds the Rust
    // and unsafe-confinement tests; recipe-checks links and runs the shipped
    // binary rather than a host approximation.
    if pattern_matches(
        "td-jail/*|td-jail/src/*|td-jail/Cargo.toml|td-jail/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-busd is target-static like td-jail, and its recipe test runs the
    // shipped binary's own codec selftest: the same committed byte streams the
    // host tests decode, decoded by the target build. Host cargo holds the Rust
    // rules and the no-unsafe confinement test.
    //
    // spec/ holds interop DATA — recorded conversations, and upstream's own
    // auth scripts a directory deeper — and examples/ the recorder that writes
    // the former. All are host-side: src/recorded.rs and src/authscript.rs
    // replay them under cfg(test), so the recipe never stages them. All already
    // match `td-busd/*`, at either depth, since `glob_match` is fnmatch WITHOUT
    // FNM_PATHNAME and its star crosses `/`. They are named in the assertions
    // below rather than here: an added alternative would change no decision
    // while implying the star stops at a separator.
    //
    // The recipe-checks selection below is wider than these two paths need,
    // since the recipe never sees them. That over-selection predates this and
    // is left alone rather than special-cased here.
    if pattern_matches(
        "td-busd/*|td-busd/src/*|td-busd/Cargo.toml|td-busd/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The first portal is another target-static process. Its recipe stages its
    // own sources plus the broker's canonical message/name/wire modules; the
    // td-busd arm above already sends those shared-module changes through the
    // same full cargo and recipe tiers.
    if pattern_matches(
        "td-portal/*|td-portal/src/*|td-portal/Cargo.toml|td-portal/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-audio: the audio daemon. A dependency-free crate embedded into its
    // target-static recipe. Host cargo holds its PCM struct-layout, discovery,
    // mixer, tone and unsafe-confinement assertions; recipe-checks holds the
    // source-built static link. It is not selected into an image yet — the
    // `/dev/snd` ownership, the unit, and the service-only credential class
    // applications/audio.md#the-daemon-and-its-account names are still owed — so there is no image
    // assertion to route to.
    if pattern_matches(
        "td-audio/*|td-audio/src/*|td-audio/Cargo.toml|td-audio/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The collector is a dependency-free crate embedded into its target-static
    // recipe and packed into system-x86-64. Host cargo holds its parser,
    // boundedness, and unsafe-confinement assertions; recipe-checks holds the
    // source-built static link and image integration.
    if pattern_matches(
        "td-profiler/*|td-profiler/src/*|td-profiler/Cargo.toml|td-profiler/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-install: the disk installer. Same standalone-crate shape as td-boot, and
    // it shares that crate's `protocol.rs` plus the engine GPT/FAT32/CRC-32
    // writers through `#[path]`, so host cargo is what holds its Rust rules and
    // its layout tests. `recipe-checks` joins them because `td-install.rs` now
    // links the same source statically for the target and `td-install-test.rs`
    // runs THAT binary over a real destination — a link regression and a
    // signature written to the wrong offset are both invisible to host cargo.
    if pattern_matches(
        "td-install/*|td-install/src/*|td-install-consent/*|td-install-consent/src/*|td-install-plan/*|td-install-plan/src/*|td-install/Cargo.toml|td-install/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-netd: the target-built static network bring-up daemon — SAME shape as
    // td-kexec. A standalone dependency-free pure-std crate OUTSIDE the engine, so
    // route it to the cargo-test preflight (host-native clippy/test). Its src/main.rs
    // is `include_str!`'d verbatim into the td-netd RECIPE AND packed into
    // system-x86-64, so a helper-source edit changes the TARGET artifact and a
    // static-link regression is invisible to host cargo; also route to
    // recipe-checks (which statically links + shape-asserts it via
    // td-netd-test). Its RECIPE files under recipes/src/recipes/ are routed by the
    // recipes arm above, not here.
    if pattern_matches(
        "td-netd/*|td-netd/src/*|td-netd/Cargo.toml|td-netd/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-sh: the target-built POSIX shell, a standalone std-only crate OUTSIDE the
    // engine workspace — same routing as td-txt below, and for the same reason. Its
    // lib.rs conformance harness + unit tests lint/test on the host cargo-test
    // preflight. src/main.rs is `include_str!`'d into the td-sh RECIPE, so a
    // source edit changes the TARGET artifact and a static-link regression is
    // invisible to host cargo — so also route to recipe-checks, which statically
    // links it and runs `-c 'exit 0'` via td-sh-test.
    //
    // What recipe-checks does NOT cover: td-sh is packed into system-x86-64 and IS
    // the boot path since the flip — both `/init`s and every generated /etc script
    // are interpreted by it, and td-login execs it by absolute path — but
    // `system-x86-64` owns no gated check (it is absent from `check-list`), so its
    // `shape_check` probes of the packed shell and the boot oracle behind
    // `native-boot-system` run only in the integration tier (`td-builder check
    // integration`), which main runs after a landing. In the
    // gates, the host-side recipe TESTS are what stand in, and they are
    // cargo-test's.
    //
    // Its RECIPE files under recipes/src/recipes/ are routed by the recipes arm
    // above, not here. The spec/ corpus and tests/ carry no standalone shell
    // scripts, so no shell-syntax.
    if pattern_matches(
        "td-sh/*|td-sh/src/*|td-sh-syntax/*|td-sh-syntax/src/*|td-sh/tests/*|td-sh/spec/*|td-sh/Cargo.toml|td-sh/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-txt: the target-built static TEXT multicall (grep/sed), a standalone
    // std-only crate OUTSIDE the engine workspace — same routing as td-sh. Its
    // lib.rs conformance harness, its unit tests, and the corpus run (the vendored
    // GNU grep/sed suites in spec/) all ride the host cargo-test preflight.
    // src/main.rs and its modules are `include_str!`'d into the td-txt
    // RECIPE, so a source edit changes the TARGET artifact and a static-link
    // regression is invisible to host cargo — so also route to recipe-checks
    // (recipe-checks statically links + smoke-runs it via td-txt-test) AND it is
    // packed into system-x86-64, serving /bin/grep and /bin/sed. That farm is on the
    // BOOT PATH — /etc/rootcheck greps /proc/mounts with it — so recipe-checks
    // is also what runs the td-vmm boot oracle that waits for TD_TXT_RUNTIME_MARKER. Its
    // RECIPE files under recipes/src/recipes/ are routed by the recipes arm above,
    // not here. spec/ holds corpus DATA (no standalone shell scripts), so no
    // shell-syntax preflight.
    if pattern_matches(
        "td-awk/*|td-awk/src/*|td-awk/tests/*|td-txt/*|td-txt/src/*|td-txt-model/*|td-txt-model/src/*|td-txt/tests/*|td-txt/examples/*|td-txt/spec/*|td-txt/spec/gnu-grep/*|td-txt/spec/gnu-sed/*|td-txt/Cargo.toml|td-txt/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-util: the target-built static diagnostics multicall (clear/which/free/ps/
    // dmesg), a standalone std-only crate OUTSIDE the engine workspace — same routing
    // as td-sh. Its unit tests lint/test on the host cargo-test preflight;
    // src/main.rs and its modules are `include_str!`'d into the td-util RECIPE, so a
    // source edit changes the TARGET artifact and a static-link regression is
    // invisible to host cargo — so also route to recipe-checks (recipe-checks
    // statically links + exercises it via td-util-test) AND it is packed into
    // system-x86-64, serving the /bin diagnostics farm. Its RECIPE files under
    // recipes/src/recipes/ are routed by the recipes arm above, not here.
    if pattern_matches(
        "td-util/*|td-util/src/*|td-util-model/*|td-util-model/src/*|td-util/Cargo.toml|td-util/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-news and td-mail: the feed reader and the mail client, each in a
    // td-ui window, standalone crates OUTSIDE the engine workspace built
    // static by the Cargo runner from their own `local_source` tree with
    // the toolkit staged beside it, as td-taskmgr is. The staged identity is
    // re-derived live from the checkout on every run (re #469 local-source-
    // roster split), so a retained edit selects no local-source preflight;
    // the source takes the cargo-test preflight and the realized-output proofs
    // (the `news` and `mail` package checks, td-firstboot-test,
    // rust-userland-auto-test) through recipe-checks. td-open, the link
    // opener both packages ship, is built and proved the same way.
    if (p.starts_with("td-news/") || p.starts_with("td-mail/") || p.starts_with("td-open/"))
        && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-install-vm-test: a standalone std-only crate OUTSIDE the engine
    // workspace, built static by direct rustc like td-util — but from a
    // `local_source` tree rather than `include_str!`, so the whole tree is
    // the `<crate>-source` seed. That identity is re-derived live from the
    // checkout on every run (re #469 local-source-roster split), so an edit
    // here selects no local-source preflight. Unit and integration
    // tests lint/test on the host cargo-test preflight; the recipe-checks
    // that build the program prove the static link. Its RECIPE files are
    // routed by the recipes arm above, not here.
    if local_source_crate(p).is_some() {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-firstboot: the target-built static per-machine identity provisioner
    // (machine-id, the SSH host key, a deny-all authorized_keys under /var/lib/td),
    // a standalone std-only crate OUTSIDE the engine workspace — same routing as
    // td-util. Its unit tests (the /proc/mounts persistence decision, the machine-id
    // format, the argv) lint/test on the host cargo-test preflight;
    // src/main.rs and its modules are `include_str!`'d into the td-firstboot RECIPE,
    // so a source edit changes the TARGET artifact and a static-link regression is
    // invisible to host cargo — so also route to recipe-checks (recipe-checks
    // statically links + exercises provisioning twice via
    // td-firstboot-test) AND it is packed into system-x86-64 as the sysinit job that
    // fills the /var targets every MUTABLE_ETC symlink points at, so a source edit
    // here decides whether a booted machine has an identity at all. Its RECIPE files
    // under recipes/src/recipes/ are routed by the recipes arm above.
    if pattern_matches(
        "td-firstboot/*|td-firstboot/src/*|td-firstboot/Cargo.toml|td-firstboot/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The review-record fixture two crates share: `td-builder ready` gates on it
    // and td-review displays it. Editing a case must run BOTH suites, which the
    // one cargo-test preflight does.
    if p == "tests/review-record.cases" {
        sel.add_preflight("cargo-test");
        return;
    }

    // The review and settings windows are static desktop packages with
    // realized-output checks. Review's App tests drive a real git repo and run only
    // on the cargo-test preflight (`--include-ignored`); recipe-checks holds
    // the static link.
    if pattern_matches("td-review/*|td-settings/*", p) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-vm is an independent host tool. It enters no bootstrap graph or
    // recipe closure, so unlike the crates above there is no target artifact
    // for recipe-checks to link.
    //
    if pattern_matches("td-vm/*", p) {
        sel.add_preflight("cargo-test");
        return;
    }

    // td-nocloud's seed writer is mounted into td-recipe-eval's native boot
    // oracles, which run on main (`BOOT_FILES`), and enters no recipe.
    if pattern_matches("td-nocloud/*", p) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        return;
    }

    // Staging leaves these trees' integration tests out of every target
    // (`td_engine::local_source::TESTS_EXCLUDED_TREES`): only Cargo runs them.
    if !p.contains("..")
        && p.split_once('/').is_some_and(|(name, rest)| {
            rest.starts_with("tests/")
                && td_engine::local_source::TESTS_EXCLUDED_TREES.contains(&name)
        })
    {
        sel.add_preflight("cargo-test");
        return;
    }

    // The forge target stages its database dependencies.
    if !p.contains("..")
        && p.split_once('/').is_some_and(|(name, _)| {
            matches!(
                name,
                "td-forge"
                    | "td-git"
                    | "td-db"
                    | "td-db-types"
                    | "td-db-client"
                    | "td-db-plan"
                    | "td-db-server"
            )
        })
    {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }
    // Mail and its private readers have no target recipe.
    if pattern_matches(
        "td-mta/*|td-mta-schema/*|td-header/*|td-mime/*|td-postgres/*",
        p,
    ) && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        return;
    }

    // The gateway and its transport stack are also built for the server image.
    if pattern_matches(
        "td-acme/*|td-crypto/*|td-http/*|td-https/*|td-transport/*",
        p,
    ) && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-pdf and its readers, td-pdf-paint and td-pdf-view, the same way as
    // td-web: td-pdf-view is a toolkit consumer built static from its own
    // `local_source` tree, with the other two staged beside it, and
    // packaged as the `pdf` application (td-pdf/DESIGN.md §8.5). Their
    // source takes the cargo-test preflight and the realized-output proofs
    // (the `pdf` package check, rust-userland-auto-test) through
    // recipe-checks.
    if (p.starts_with("td-pdf/") || p.starts_with("td-pdf-paint/") || p.starts_with("td-pdf-view/"))
        && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-source-scan is the confinement tests' shared source reader and only
    // ever a dev-dependency: no target artifact compiles it, as the recipes
    // compile its consumers' src/ with a direct rustc and no `--test` (td-svc's
    // `--test` build is tests/pair.rs, its own crate root). The cargo-test
    // preflight is everything that reads it: its own suite and lints, and through
    // the reader closure every consumer's confinement tests. td-ssh's cargo recipe
    // alone stages it, to resolve its lock, so an edit changes that source input
    // and takes the target gates with it, as td-test-compositor's does.
    // `source_scan_reaches_only_the_td_ssh_recipe` holds the premise. Outside
    // the recipe graph, td-crypto's host portable builds stage it too, its
    // manifest and lock pinned in crypto_policy.rs, to compile td-primitives'
    // tests; the cargo-test preflight's crypto validation refuses an edit to
    // either until that pin moves.
    if p.starts_with("td-source-scan/") && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-agent is a static target recipe packed into the image with a
    // realized-output check (td-agent-test), as td-review is: the host
    // preflight holds its tests and lints, recipe-checks the static link and
    // its help modes (td-agent/DESIGN.md §17).
    if p.starts_with("td-agent/") && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The editor is a static target recipe with a realized-output check
    // (td-editor-test), so a source edit changes a target artifact: the host
    // preflight holds its lock/test/clippy obligations, and
    // recipe-checks holds the static link and the headless modes. Its staged
    // identity is re-derived live, so no local-source preflight is selected.
    if (p.starts_with("td-editor/") || p.starts_with("td-editor-model/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The task manager is a static target recipe with a realized-output check.
    if (p.starts_with("td-taskmgr/") || p.starts_with("td-taskmgr-model/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The photo tool the same way: td-photo-test runs the static binary's
    // verbs over a synthetic frame in the sandbox.
    if (p.starts_with("td-photo/") || p.starts_with("td-photo-core/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The application manager the same way: td-software-test runs the
    // static binary's text modes.
    if (p.starts_with("td-software/") || p.starts_with("td-software-model/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The sound panel the same way: td-mixer-test runs the static
    // binary's usage and font notices.
    if (p.starts_with("td-mixer/") || p.starts_with("td-mixer-model/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The disk service compiles the shared volume settings and table.
    if (p.starts_with("td-disks/") || p.starts_with("td-disks-model/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The disk usage analyzer the same way: td-dua-test runs the static
    // binary's headless modes, a scanned preview frame among them.
    if (p.starts_with("td-dua/") || p.starts_with("td-dua-model/") || p.starts_with("td-desktop/"))
        && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The notebook the same way: td-pass-test runs the static binary's
    // entry, and its window's cases run under the native harness.
    if p.starts_with("td-pass/") && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // SSH the same way: td-ssh-test logs in between its static binaries and
    // stock OpenSSH, its driver staging td-firstboot's policy beside it.
    if (p.starts_with("td-ssh/") || p.starts_with("td-ssh-interop/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // Both terminals execute target-side selftests. td-term also writes
    // the terminfo entry used by the shells in td-mux.
    if pattern_matches("td-term/*|td-mux/*|td-mux-core/*", p) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    if pattern_matches("td-pinentry/*", p) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        return;
    }

    // td-web (td-web/DESIGN.md) the same way as td-news: a toolkit consumer
    // built static from its own `local_source` tree, whose staged identity
    // is re-derived live, and packaged as the `web` application. Its source
    // takes the cargo-test preflight and the realized-output proofs (the
    // `web` package check, rust-userland-auto-test) through recipe-checks.
    // Its script engine, site launcher and Unicode tables ship with it.
    if (p.starts_with("td-web/")
        || p.starts_with("td-web-content/")
        || p.starts_with("td-js/")
        || p.starts_with("td-js-web/")
        || p.starts_with("td-nfc/")
        || p.starts_with("td-ecma-regex/")
        || p.starts_with("td-unicode/"))
        && !p.contains("..")
    {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // Toolkit and PTY edits affect their standalone consumers and their
    // target recipes; locally derived source identities and realized-output
    // checks apply.
    if (p.starts_with("td-ui/") || p.starts_with("td-pty/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // The library crates the applications share are staged into their
    // recipes beside the toolkit, so an edit reaches the same consumers.
    // td-test-compositor, the native harness, is a dev-dependency only, but
    // cargo reads it to resolve the lock, so the same recipes stage it.
    const SHARED_LIBRARIES: &[&str] = &[
        "td-power/",
        "td-kvm-node/",
        "td-adblock/",
        "td-alloc/",
        "td-alloc-std/",
        "td-charset/",
        "td-calendar/",
        "td-civil/",
        "td-civil-std/",
        "td-coverage/",
        "td-draw/",
        "td-pixels/",
        "td-svg-paint/",
        "td-desktop-protocol/",
        "td-encoding/",
        "td-fetch-client/",
        "td-font/",
        "td-html/",
        "td-jpeg/",
        "td-json/",
        "td-keyboard/",
        "td-vt/",
        "td-widgets/",
        "td-kv/",
        "td-kv-format/",
        "td-regex/",
        "td-remote/",
        "td-std/",
        "td-test-compositor/",
        "td-toml/",
        "td-url/",
    ];
    if SHARED_LIBRARIES.iter().any(|dir| p.starts_with(dir)) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        // td-net builds td-alloc and td-std through td-inflate using
        // net/Cargo.lock, and reads every URL with td-url.
        if pattern_matches(
            "td-alloc/src/*|td-alloc/Cargo.toml|td-alloc/build.rs|td-std/src/*|td-std/Cargo.toml|td-std/build.rs|td-url/src/*|td-url/Cargo.toml",
            p,
        ) {
            sel.add_preflight("net-test");
        }
        // The build engine compiles this one file in by path (`sys.rs`).
        if p == "td-encoding/src/invisible.rs" {
            sel.add_target("check-engine");
        }
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-setup is a static target recipe with a realized-output check; a
    // source edit changes the eventual live installer binary as well as the
    // host-tested window.
    if (p.starts_with("td-setup/") || p.starts_with("td-setup-model/")) && !p.contains("..") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-init: the target-built static boot-glue multicall (init/reboot/poweroff/
    // halt/switch_root/cttyhack/hostname), a standalone std-only crate OUTSIDE the
    // engine workspace — same routing as td-util, which it complements. Its unit
    // tests AND its unsafe-confinement test (the scoped-allow count and the syscall
    // roster, which the compiler cannot check) run on the host cargo-test
    // preflight; src/main.rs and its modules are `include_str!`'d into the td-init
    // RECIPE, so a source edit changes the TARGET artifact and a static-link
    // regression is invisible to host cargo — so also route to recipe-checks
    // (recipe-checks statically links + exercises it via td-init-test) AND it is
    // packed into system-x86-64 as /init, the initramfs pivot, and the /bin boot-glue
    // farm, so a source edit here changes what PID 1 IS. Its RECIPE files under
    // recipes/src/recipes/ are routed by the recipes arm above.
    if pattern_matches(
        "td-init/*|td-init/src/*|td-init/Cargo.toml|td-init/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-login: the target-built static credential multicall (login, exec-*), a standalone
    // std-only crate OUTSIDE the engine workspace — same routing as td-init, whose
    // unsafe-exception shape it shares. Its unit tests AND its confinement tests (the
    // scoped-allow count, the three-syscall roster, and the ORDER the credential
    // syscalls are issued in — none of which the compiler checks) run on the host
    // cargo-test cargo-test preflight; src/main.rs and its modules are `include_str!`'d
    // into the td-login RECIPE, so a source edit changes the TARGET artifact and a
    // static-link regression is invisible to host cargo — so also route to
    // recipe-checks (recipe-checks statically links + exercises it via
    // td-login-test) AND it is packed into system-x86-64 as the /bin/login farm,
    // so a source edit here changes how the machine hands out credentials. Its RECIPE
    // files under recipes/src/recipes/ are routed by the recipes arm above, and
    // THREAT-MODEL.md by the docs arm above that — the confinement tests read the
    // crate's SOURCE, so prose no gate can check reds nothing.
    if pattern_matches(
        "td-login/*|td-login/src/*|td-login/Cargo.toml|td-login/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-svc: the target-built service supervisor and its no_std policy crate
    // OUTSIDE the engine workspace — same routing as td-login/td-init, and the
    // an unsafe exception (UNSAFE.md, td-svc): it `#![deny(unsafe_code)]`s with ONE scoped allow on
    // src/sys.rs's `syscall2`, carrying `kill(2)` alone. DESIGN.md beside it is
    // the normative spec for that surface and for why every OTHER capability it
    // needs is reachable through safe std. Its unit tests run on the host
    // cargo-test preflight;
    // src/main.rs and its modules are `include_str!`'d into the td-svc RECIPE, so
    // a source edit changes the TARGET artifact and a static-link regression is
    // invisible to host cargo — hence recipe-checks too (which
    // statically links + exercises it via td-svc-test). Its RECIPE files under
    // recipes/src/recipes/ are routed by the recipes arm above, and DESIGN.md by
    // the docs arm — no gate can check prose, so prose alone reds nothing.
    if pattern_matches(
        "td-svc/*|td-svc/src/*|td-svc-model/*|td-svc-model/src/*|td-svc/Cargo.toml|td-svc/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // td-seatd and td-compositor are the target-built single-user UI substrate.
    // Both are standalone dependency-free crates whose sources are embedded into
    // target-static recipes and packed into system-x86-64. Host cargo holds their
    // Rust rules and confinement tests; recipe-checks holds the static link and
    // boot integration. DESIGN.md remains documentation-only under the docs arm.
    if pattern_matches(
        "td-seatd/*|td-seatd/src/*|td-seatd/Cargo.toml|td-seatd/Cargo.lock|td-compositor/*|td-compositor/src/*|td-compositor/Cargo.toml|td-compositor/Cargo.lock",
        p,
    ) {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    if p.starts_with("td-authd/") {
        sel.add_preflight("cargo-test");
        sel.add_target("check");
        sel.add_target("recipe-checks");
        return;
    }

    // A path inside a crate the roster DISCOVERED, that no arm above maps: the
    // crate is new. Deriving the roster is only half of "a crate joins the gate
    // by existing" — the other half is being SELECTED. Without this the roster
    // would carry the crate while a branch touching only that crate never ran
    // the commands that compile it, so its lock guard, tests and clippy would
    // be listed and never executed. The targets stay the catch-all's: which
    // recipe embeds a new crate, if any, is exactly what an author still has to
    // say, and the note keeps asking them to.
    match roster {
        Ok(crates) => {
            let mine = crates.iter().find(|c| {
                // The separator matters: `td-shell/x` is not `td-sh/x`.
                p.starts_with(&c.name) && p.as_bytes().get(c.name.len()) == Some(&b'/')
            });
            if let Some(krate) = mine.map(|c| c.name.as_str()) {
                sel.add_preflight("cargo-test");
                sel.add_target("check");
                // Deliberately NOT the "No mapping for" wording: that
                // prefix is how `selects_checks_with` tells a mapped path
                // from scratch, and an untracked file in a new crate DOES
                // route to a real check now. Calling it unmapped would let
                // `ready` wave it through as a scratch note.
                sel.add_note(&format!(
                    "{p} is in discovered crate {krate} — running its cargo-test \
                     preflight and the full check. Add a mapping in \
                     builder/src/affected.rs for a narrower answer."
                ));
                return;
            }
        }
        // Never in silence: the fallback below is still the whole behavioural
        // tier, but it is NOT the preflight, and a reader has to be told which
        // answer they got.
        Err(e) => sel.add_note(&format!(
            "the gate roster could not be read ({e}) — no cargo-test preflight \
             was selected for {p}"
        )),
    }

    // A Rust file no arm above maps is outside every format root, and the
    // cargo-test preflight's format check refuses it by name: selecting the
    // preflight is what makes a new tree of Rust red rather than go unchecked.
    if p.ends_with(".rs") {
        sel.add_preflight("cargo-test");
    }

    // Catch-all: an unmapped path used to require the FULL loop; it now runs
    // the whole behavioral tier — there is no narrower honest answer.
    sel.add_target("check");
    sel.add_note(&format!(
        "No mapping for {p} — running the full check. Update \
         builder/src/affected.rs with a mapping for it."
    ));
}

// ---------------------------------------------------------------------------
// Rendering — byte-for-byte with the shell's stdout.
// ---------------------------------------------------------------------------

/// The shell scripts' syntax check, one `sh -n` per script: given several
/// names at once, sh checks the first and hands the rest to it as its
/// arguments.
const SHELL_SYNTAX: &str = "for f in start build-vm build-iso build-server-image test-iso publish host-preflight.sh install-fonts install-apps tests/*.sh ci/*.sh; do sh -n \"$f\" || exit 1; done";

fn gate_executable(admission: &allocation::Alloc) -> Result<PathBuf, String> {
    std::env::current_exe().map_err(|e| {
        allocation::format_in(admission, format_args!("gate executable: {e}")).unwrap_or_default()
    })
}

fn command_path<'a>(admission: &allocation::Alloc, binary: &'a Path) -> Result<&'a str, String> {
    binary
        .to_str()
        .filter(|p| !p.contains('\''))
        .ok_or_else(|| {
            allocation::string_in(admission, "gate executable path cannot be shell-quoted")
                .unwrap_or_default()
        })
}

/// Run either the repository format check or the native network gate.
fn gate_command(admission: &allocation::Alloc, net_test: bool) -> Result<String, String> {
    let binary = gate_executable(admission)?;
    render_gate_command(admission, &binary, net_test)
}

fn render_gate_command(
    admission: &allocation::Alloc,
    binary: &Path,
    net_test: bool,
) -> Result<String, String> {
    let path = command_path(admission, binary)?;
    let mut cmd = String::new();
    let suffix = if net_test {
        "' gate-crates net-test"
    } else {
        "' gate-crates fmt --all"
    };
    allocation::reserve_string_in(admission, &mut cmd, 1 + path.len() + suffix.len())
        .map_err(|_| String::new())?;
    allocation::write_fmt_in(admission, &mut cmd, format_args!("'{path}{suffix}"))
        .map_err(|_| String::new())?;
    Ok(cmd)
}

pub(crate) fn net_test_cargo(
    admission: &allocation::Alloc,
    root: &Path,
    native_td: bool,
) -> Result<Command, String> {
    let mut cargo = Command::new("cargo");
    crate::host_bin::preflight_profiles(&mut cargo);
    cargo.current_dir(root).args([
        "test",
        "--frozen",
        "--manifest-path",
        "net/Cargo.toml",
        "--config",
        "env.TD_TEST_TRUSTED_ROOT.value=\"1\"",
        "--config",
        "env.TD_TEST_TRUSTED_ROOT.force=true",
    ]);
    if native_td {
        crate::check_loop::host_net_crates(root)?;
        crate::host_bin::configure_net_vendor(admission, root, &mut cargo)?;
    }
    Ok(cargo)
}

fn run_net_test(admission: &allocation::Alloc, root: &Path) -> Result<ExitCode, String> {
    let native_td = crate::stage0::HostFacts::read().native_td;
    let mut cargo = net_test_cargo(admission, root, native_td)?;
    // Feed fixtures require disk. td mounts /tmp on tmpfs, including the
    // check host's default request TMPDIR. Keep a caller-selected TMPDIR.
    let temp = std::env::var_os("TMPDIR").filter(|value| !value.is_empty());
    let _scratch = if native_td
        && (temp.is_none() || temp == std::env::var_os(crate::check_host::REQUEST_TMPDIR_ENV))
    {
        let scratch = crate::host_sandbox_scratch(root)?;
        cargo.env("TMPDIR", &scratch.tmp);
        Some(scratch)
    } else {
        None
    };
    cargo
        .status()
        .map(crate::test_root::exit_code)
        .map_err(|e| {
            allocation::format_in(admission, format_args!("start cargo test: {e}"))
                .unwrap_or_default()
        })
}

fn preflight_cmd(
    admission: &allocation::Alloc,
    memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    name: &str,
    changed: &[String],
) -> Option<std::borrow::Cow<'static, str>> {
    use std::borrow::Cow;
    match name {
        "shell-syntax" => Some(Cow::Owned(format!("  {}", SHELL_SYNTAX))),
        "start-bootstrap" => Some(Cow::Borrowed("  sh tests/start.sh")),
        "host-run-entry" => Some(Cow::Borrowed("  sh tests/host-run.sh")),
        "heal-revert" => Some(Cow::Borrowed("  sh tests/heal-revert.sh")),
        // Rendered from the SAME list that runs, so a scoped run cannot print a
        // command it will not issue — the dry run is what a reader trusts.
        "cargo-test" => {
            let line = match cargo_test_cmds(admission, memo, root, changed) {
                Ok(cmds) => render_cargo_test(admission, &cmds),
                Err(e) if e.is_empty() => None,
                Err(e) => allocation::format_in(
                    admission,
                    format_args!("  cargo-test: UNAVAILABLE — {e}"),
                )
                .ok(),
            };
            Some(line.map(Cow::Owned).unwrap_or(Cow::Borrowed(
                "  cargo-test: UNAVAILABLE — buffer allocation refused",
            )))
        }
        // Named as the other lines name it; the run spells out this binary.
        "format" => Some(Cow::Borrowed("  td-builder gate-crates fmt --all")),
        "net-test" => Some(Cow::Borrowed("  td-builder gate-crates net-test")),
        "affected-self-test" => Some(Cow::Borrowed("  td-builder affected-checks --self-test")),
        "local-source-roster" => Some(Cow::Borrowed(
            "  td-recipe-eval local-source-roster --check",
        )),
        _ => None,
    }
}

/// The one-line summary of a cargo-test command set: the historical wording,
/// with the manifests it will actually visit.
fn render_cargo_test(admission: &allocation::Alloc, cmds: &[CargoLeg]) -> Option<String> {
    let workspace = cmds
        .iter()
        .any(|leg| leg.name.is_none() && (leg.is_test() || leg.action == CargoAction::Clippy));
    let mut output = String::new();
    let mut append = |s: &str| allocation::push_str_in(admission, &mut output, s).ok();
    append("  rustfmt --check (every Rust file) + cargo test + clippy --frozen")?;
    if workspace {
        append(" --workspace (builder/recipes/engine)")?;
    }
    let mut separator = workspace;
    for (i, cmd) in cmds.iter().enumerate() {
        let Some(name) = cmd.member_name() else {
            continue;
        };
        if cmds
            .iter()
            .take(i)
            .any(|leg| leg.member_name() == Some(name))
        {
            continue;
        }
        if separator {
            append(" +")?;
        }
        separator = true;
        append(" --manifest-path ")?;
        append(name)?;
        append("/Cargo.toml")?;
        let member = || cmds.iter().filter(|leg| leg.member_name() == Some(name));
        let primary = member().find(|leg| matches!(leg.action, CargoAction::Test { .. }));
        if let Some(args) = primary.and_then(CargoLeg::test_suffix) {
            append(" -- ")?;
            append(args)?;
        }
        if let Some(extra) = member()
            .find(|leg| matches!(leg.action, CargoAction::ExtraTest { .. }))
            .and_then(CargoLeg::test_suffix)
        {
            append(" [also ")?;
            append(extra)?;
            append("]")?;
        }
        if member().any(|leg| leg.action == CargoAction::Native) {
            append(if member().any(CargoLeg::is_test) {
                " [native compositor tool + tests]"
            } else {
                " [native compositor tool + tests only]"
            })?;
        }
    }
    Some(output)
}

struct Header<'a> {
    /// Every tracked path counts as changed.
    all: bool,
    explicit: bool,
    base: &'a str,
    merge_base: &'a str,
}

/// Produce the full dry-run stdout (the text the shell prints before executing),
/// including the trailing "Dry run only" note when `run` is false.
fn format_output(
    admission: &allocation::Alloc,
    mut memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    header: &Header,
    changed: &[String],
    sel: &Selection,
    run: bool,
) -> String {
    let mut o = String::new();
    if header.explicit {
        o.push_str("affected-checks: explicit path mode\n");
    } else {
        o.push_str(&format!(
            "affected-checks: base={} merge-base={}\n",
            header.base, header.merge_base
        ));
    }
    o.push('\n');
    o.push_str(match header.all {
        true => "Changed paths:\n  every tracked file\n",
        false => "Changed paths:\n",
    });
    for p in changed.iter().filter(|_| !header.all) {
        o.push_str(&format!("  {p}\n"));
    }
    o.push('\n');

    if sel.preflights.is_empty() && sel.targets.is_empty() {
        o.push_str("Selected checks: none (docs-only or ignored local metadata)\n");
    } else {
        o.push_str("Selected checks:\n");
        for pre in sel.preflight_steps() {
            if let Some(cmd) = preflight_cmd(admission, memo.as_deref_mut(), root, pre, changed) {
                o.push_str(&cmd);
                o.push('\n');
            }
        }
        if let Some(line) = check_line(&sel.targets) {
            o.push_str(&line);
            if let Some(scope) = check_scope(root, changed, &sel.targets) {
                o.push_str(&format!(
                    "  recipe-checks scope: {} ({} on the command above)\n",
                    scope.join(" "),
                    crate::check_loop::CHECK_SCOPE_ENV
                ));
            }
            if runs_recipe_checks(&sel.targets) {
                if !crate::forge_manifest::active() {
                    o.push_str(&format!(
                        "  recipe-checks defers to main each check whose key differs from a \
                         pass here only in the builder engine or evaluator ({} on the \
                         command above)\n",
                        td_engine::exit::CHECK_DEFER_ENV
                    ));
                } else {
                    o.push_str(
                        "  recipe-checks defers nothing: forge mode weighs deferral \
                         against main's passes alone, and imports none yet\n",
                    );
                }
            }
        }
    }
    // What a selection that runs the gates leaves to main, said where
    // `ready` shows it.
    if !sel.targets.is_empty() {
        o.push_str(&format!("  {}\n", crate::integration::deferred_note()));
    }

    o.push('\n');
    if header.explicit {
        o.push_str("Waiver: inspection only (--path does not prove the branch diff)\n");
        // Nothing escalates to the full loop, so the branch-mode policy is always waived.
        o.push_str("Branch-mode policy for these paths: the full check would be waived\n");
    } else {
        o.push_str("Waiver: the full check waived by affected-checks for this diff\n");
    }

    if !sel.notes.is_empty() {
        o.push('\n');
        o.push_str("Notes:\n");
        for n in &sel.notes {
            o.push_str(&format!("  - {n}\n"));
        }
    }

    if !run {
        o.push('\n');
        o.push_str("Dry run only. Re-run with --run to execute.\n");
    }
    o
}

/// The untracked paths that route to a real check, with the roster read ONCE.
///
/// `ready` asks this of every untracked file, which the committed-only checks
/// do not see but a compile does. The roster is hoisted out of the filter
/// rather than re-scanning the tree and re-parsing every manifest per path
/// (AGENTS.md, 'Rust code': keep work out of hot loops), and an empty list
/// scans nothing at all.
pub(crate) fn blocking_untracked<'a>(root: &Path, paths: &[&'a str]) -> Vec<&'a str> {
    if paths.is_empty() {
        return Vec::new();
    }
    let roster = discover_gate_crates(root);
    paths
        .iter()
        .copied()
        .filter(|p| selects_checks_with(root, &roster, p))
        .collect()
}

/// Whether ONE path routes to any check at all. Asking the real mapping beats
/// guessing by extension.
fn selects_checks_with(root: &Path, roster: &Result<Vec<GateCrate>, String>, path: &str) -> bool {
    let mut sel = Selection::default();
    map_path(root, roster, path, &mut sel);
    // The catch-all arm adds `check` to EVERY unmapped path, so "selected
    // something" is true of any file at all — scratch notes included. The note
    // it leaves behind is what tells a mapped path from an unmapped one, and
    // only a mapped one has any business reddening a pre-push gate.
    !sel.notes.iter().any(|n| n.starts_with("No mapping for"))
        && (!sel.preflights.is_empty() || !sel.targets.is_empty())
}

fn compute_selection(root: &Path, changed: &[String]) -> Selection {
    // Resolved ONCE for the whole diff: the new-crate arm would otherwise
    // re-scan the tree for every unmapped path (AGENTS.md, 'Rust code': keep
    // work out of hot loops), and two scans in one run could disagree about
    // which crates exist.
    let roster = discover_gate_crates(root);
    select_paths(root, &roster, changed.iter().map(String::as_str))
}

fn select_paths<'a>(
    root: &Path,
    roster: &Result<Vec<GateCrate>, String>,
    changed: impl Iterator<Item = &'a str>,
) -> Selection {
    let mut sel = Selection::default();
    for p in changed {
        if !p.is_empty() {
            map_path(root, roster, p, &mut sel);
            if boot_path(p) {
                sel.add_note(&format!(
                    "{p} is on the boot path: the system-level KVM oracles \
                     run on main after it lands; `td-builder check {}` runs \
                     them here by hand",
                    crate::integration::GOAL
                ));
            }
        }
    }
    sel
}

/// The crates the system image boots through or the oracles drive: init,
/// the shell its scripts run in, the boot protocol and kexec, login, the
/// service supervisor, first boot, the installer with its test driver and
/// the formatter it and a live boot run (td-btrfs and td-btrfs-format),
/// and the libraries
/// td-boot links for volume discovery, its PCR 11 measurement and the live
/// selector's PCR 12 cap: td-protector with its td-luks header reader,
/// td-tpm and td-json; and td-vmm with td-vtpm, the TPM it presents.
/// td-fs, which td-boot and the installer compile in, and td-primitives,
/// td-vtpm's cryptography, are left out by decision: their changes run
/// the gates on a branch and the oracles on main.
/// A change to one's code, manifest, lock or build script, or to its recipe
/// file of the same name, is named in the selection's notes as on the boot
/// path. The integration tier still runs on main alone: a branch's `ready`
/// never waits on the KVM oracles. Its tests, docs and ignore files are not
/// named.
const BOOT_CRATES: &[&str] = &[
    "td-boot",
    "td-btrfs",
    "td-btrfs-format",
    "td-desktop-peer",
    "td-firstboot",
    "td-init",
    "td-install",
    "td-install-consent",
    "td-install-plan",
    "td-install-vm-test",
    "td-json",
    "td-kexec",
    "td-login",
    "td-luks",
    "td-protector",
    "td-sh",
    "td-sh-syntax",
    "td-svc",
    "td-svc-model",
    "td-tpm",
    "td-vmm",
    "td-vtpm",
];

/// Beyond the boot crates: the kernel and system recipes, the oracles'
/// own code, and the tier's runner. A name ending `/` is a directory.
const BOOT_FILES: &[&str] = &[
    "td-disks-model/src/disk_name.rs",
    "recipes/src/recipes/linux-x86-64.rs",
    "recipes/src/recipes/linux-x86-64.config",
    "recipes/src/recipes/kernel-probe-initramfs.rs",
    "recipes/src/recipes/system-x86-64.rs",
    "recipes/src/recipes/server-x86-64.rs",
    "recipes/src/recipes/builder-server-x86-64.rs",
    "recipes/src/recipes/forge-server-x86-64.rs",
    "recipes/src/recipes/td-forge-test.rs",
    "recipes/src/fixtures/forge_probe.rs",
    "td-forge/src/appliance.rs",
    "td-forge/src/appliance/",
    "recipes/src/bin/td_recipe_eval/checks/native_boot.rs",
    "recipes/src/bin/td_recipe_eval/checks/native_boot/",
    "recipes/src/bin/td_recipe_eval/checks/provisioned_account.rs",
    "td-nocloud/src/seed.rs",
    "builder/src/integration.rs",
    "builder/src/native_tests.rs",
];

fn boot_path(p: &str) -> bool {
    let crate_file = BOOT_CRATES.iter().any(|c| {
        p.strip_prefix(c)
            .and_then(|r| r.strip_prefix('/'))
            .is_some_and(|r| {
                r.starts_with("src/") || matches!(r, "Cargo.toml" | "Cargo.lock" | "build.rs")
            })
            || p.strip_prefix("recipes/src/recipes/")
                .and_then(|f| f.strip_suffix(".rs"))
                == Some(c)
    });
    crate_file
        || BOOT_FILES.iter().any(|b| {
            if b.ends_with('/') {
                p.starts_with(b)
            } else {
                p == *b
            }
        })
}

// ---------------------------------------------------------------------------
// Self-test — the shell `run_self_test`, ported to native assertions. Returns the
// list of failure messages (empty ⇒ pass). The durable guard (no Guix, no shell).
// ---------------------------------------------------------------------------

const HELP: &str = "\
Select a right-sized check set from the diff against main.

  td-builder affected-checks              # print selected checks
  td-builder affected-checks --run        # execute selected checks
  td-builder affected-checks --base main  # compare against another base
  td-builder affected-checks --path FILE  # inspect the mapping for FILE
  td-builder affected-checks --all        # select as if every tracked file changed
  td-builder affected-checks --self-test  # verify the mapping table

This is the local PR-readiness gate for diffs it can classify. It maps changed
paths to focused gate targets and prints whether the full check is waived or
still required.
";

/// The dry-run render for `--path PATH` (explicit mode, run=0) — the exact text
/// the shell `$0 --path PATH` prints, used by the self-test and the differential.
fn path_output(
    admission: &allocation::Alloc,
    memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    path: &str,
) -> String {
    let mut changed: Vec<String> = vec![path.to_string()];
    changed.retain(|s| !s.is_empty());
    changed.sort();
    changed.dedup();
    let sel = compute_selection(root, &changed);
    let header = Header {
        all: false,
        explicit: true,
        base: "origin/main",
        merge_base: "",
    };
    format_output(admission, memo, root, &header, &changed, &sel, false)
}

/// The command that runs `targets`, printed VERBATIM as `--run` executes it
/// but for the `--resume` `run_self_check` adds, which skips only gates
/// journaled green for this exact content and changes no verdict.
/// `check <gate>` is not redundant even though the tier already selects the gate:
/// naming it makes it an EXPLICIT goal, and a `non_blocking` gate's failure reds
/// the run only when it is explicit (`gates::explicit_goal_indices`). Collapsing
/// the list would print a command that greens where `--run` reds.
fn check_line(targets: &[String]) -> Option<String> {
    (!targets.is_empty()).then(|| format!("  td-builder check {}\n", targets.join(" ")))
}

fn last_check_targets(output: &str) -> Vec<String> {
    let mut line: Option<&str> = None;
    for l in output.lines() {
        if let Some(rest) = l.strip_prefix("  td-builder check ") {
            line = Some(rest);
        }
    }
    line.map(|l| l.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default()
}

fn run_self_test(admission: &allocation::Alloc, root: &Path) -> Vec<String> {
    // Every assertion selects over this one unchanging tree.
    let roster = discover_gate_crates(root);
    let select = |path: &str| select_paths(root, &roster, std::iter::once(path));
    let mut memo = ReaderGraphMemo::default();
    let mut failures: Vec<String> = Vec::new();
    let mut fail = |m: String| failures.push(m);

    // Parse the same line the dry run prints. Only output assertions need
    // to construct the Cargo command list and compute recipe scope.
    let has_target = |path: &str, target: &str| -> bool {
        check_line(&select(path).targets)
            .is_some_and(|line| last_check_targets(&line).iter().any(|t| t == target))
    };
    // Preflights are not on the check-target lines at all, so a target
    // assertion cannot see them: read the selection directly.
    let selects_preflight = |path: &str, preflight: &str| -> bool {
        select(path).preflights.iter().any(|p| p == preflight)
    };
    macro_rules! assert_target {
        ($path:expr, $target:expr) => {
            if !has_target($path, $target) {
                fail(format!("{}: expected check target '{}'", $path, $target));
            }
        };
    }
    macro_rules! assert_runs {
        ($path:expr, $target:expr) => {
            if !has_target($path, $target) {
                fail(format!(
                    "{}: expected PER-PR (run) target '{}'",
                    $path, $target
                ));
            }
        };
    }
    macro_rules! assert_preflight {
        ($path:expr, $preflight:expr) => {
            if !selects_preflight($path, $preflight) {
                fail(format!("{}: expected preflight '{}'", $path, $preflight));
            }
        };
    }
    macro_rules! assert_no_preflight {
        ($path:expr, $preflight:expr) => {
            if selects_preflight($path, $preflight) {
                fail(format!(
                    "{}: must NOT select preflight '{}'",
                    $path, $preflight
                ));
            }
        };
    }
    macro_rules! assert_no_target {
        ($path:expr, $target:expr) => {
            if has_target($path, $target) {
                fail(format!("{}: must NOT select target '{}'", $path, $target));
            }
        };
    }
    macro_rules! assert_contains {
        ($path:expr, $needle:expr) => {{
            let out = path_output(admission, Some(&mut memo), root, $path);
            if !out.contains($needle) {
                fail(format!("{}: missing '{}'", $path, $needle));
            }
        }};
    }
    macro_rules! assert_not_contains {
        ($path:expr, $needle:expr) => {{
            let out = path_output(admission, Some(&mut memo), root, $path);
            if out.contains($needle) {
                fail(format!("{}: must not mention '{}'", $path, $needle));
            }
        }};
    }
    macro_rules! assert_branch_policy {
        ($path:expr, $policy:expr) => {{
            let out = path_output(admission, Some(&mut memo), root, $path);
            let needle = format!("Branch-mode policy for these paths: {}", $policy);
            if !out.contains(&needle) {
                fail(format!("{}: missing '{}'", $path, needle));
            }
        }};
    }

    // --help honesty (the shell asserts the usage extractor stops at the first
    // non-comment line — trivially structural for the Rust static help string).
    if !HELP.contains("--self-test") {
        fail("--help: missing '--self-test'".into());
    }
    if HELP.contains("set -euo pipefail") {
        fail("--help: unexpectedly contains 'set -euo pipefail'".into());
    }
    if HELP.contains("cd \"$(dirname \"$0\")/..\"") {
        fail("--help: unexpectedly contains shell cd line".into());
    }

    // Default-coverage classifier.
    if !default_check_covers_target(root, "check-fast") {
        fail("default coverage: missing check-fast".into());
    }
    if !default_check_covers_target(root, "build-recipes") {
        fail("default coverage: missing build-recipes".into());
    }
    if !default_check_covers_target(root, "cargo-test") {
        fail("default coverage: missing cargo-test".into());
    }
    if !default_check_covers_target(root, "check") {
        fail("default coverage: missing check (the whole behavioral tier)".into());
    }
    // A negative case: the classifier must not answer "covered" for everything.
    // `check-engine` is a tier keyword the plain `check` does NOT expand to, and it
    // is not a gate name, so it must classify as NOT covered.
    if default_check_covers_target(root, "check-engine") {
        fail("default coverage: check-engine is not covered by the plain check".into());
    }
    if default_check_covers_target(root, "no-such-gate-xyz") {
        fail("default coverage: an unknown target must not classify as covered".into());
    }
    if !default_check_covers_target(root, "recipe-checks") {
        fail("default coverage: recipe-checks is covered by the plain check".into());
    }

    // Every gate file maps (via the builder/src/gate_defs/*.rs arm) to its own gate target.
    match gate_files(root) {
        Err(e) => fail(format!("gate defs unreadable: {e}")),
        // Zero files is the vacuous pass this whole loop would otherwise be.
        Ok(fs) if fs.is_empty() => fail("gate defs: none found to check".into()),
        Ok(fs) => {
            for f in fs {
                let Some(name) = f.file_name() else {
                    fail(format!("{}: no file name", f.display()));
                    continue;
                };
                let rel = format!("builder/src/gate_defs/{}", name.to_string_lossy());
                match target_from_gate_file(&f) {
                    Some(gate) if !gate.is_empty() => assert_target!(&rel, &gate),
                    _ => fail(format!("{rel}: no gate registration found")),
                }
            }
        }
    }

    // Every BUILD_GATE is selected by the build phase's tombstones.
    for bg in build_gates(root) {
        assert_target!("tests/build-recipes.sh", &bg);
        assert_target!("tests/cache-lib.sh", &bg);
    }

    assert_target!("tests/recipe-checks.sh", "recipe-checks");
    for tombstone in [
        "tests/chain-cache-lib.sh",
        "tests/chain-cache.sh",
        "tests/bootstrap-chain.sh",
        "tests/ladder-lib.sh",
        "tests/repro-lib.sh",
    ] {
        assert_target!(tombstone, "recipe-checks");
    }
    assert_preflight!("tests/td-feed.index", "shell-syntax");
    assert_preflight!("tests/td-feed.index", "cargo-test");
    assert_no_target!("tests/td-feed.index", "check");
    assert_no_target!("tests/td-feed.index", "recipe-checks");
    // The stage0 ladder's deleting diff routes to what read it.
    for tombstone in [
        "builder/src/gate_defs/360-bootstrap-seed.rs",
        "builder/src/gate_defs/426-bootstrap-x86_64-self-gcc-store-native.rs",
        "seed/patches/glibc-boot-2.16.0.patch",
        "seed/stage0/AMD64/hex0_AMD64.hex0",
        "tests/td-toolchain.lock",
        "tools/resolve-toolchain.sh",
    ] {
        assert_target!(tombstone, "recipe-checks");
        assert_target!(tombstone, "recipe-rs");
        assert_no_target!(tombstone, "check");
    }

    // A gate-file change still selects the dispatcher's own self-test preflight
    // (now the in-process `td-builder affected-checks --self-test`) and is waived.
    assert_contains!(
        "builder/src/gate_defs/325-cargo-test.rs",
        "td-builder affected-checks --self-test"
    );
    assert_branch_policy!(
        "builder/src/gate_defs/325-cargo-test.rs",
        "the full check would be waived"
    );
    assert_branch_policy!("tests/repro-lib.sh", "the full check would be waived");
    // Native (typed-Rust) gate bodies (#318 axis 3): a body change runs its gates
    // (the former tests/store-*.sh / gate-script mapping) + the engine smoke.
    assert_target!("builder/src/gate_bodies.rs", "store-register");
    assert_target!("builder/src/gate_bodies.rs", "store-ns");
    assert_target!("builder/src/gate_bodies.rs", "check-engine");
    assert_target!("builder/src/gate_bodies.rs", "recipe-rs");
    assert_target!("builder/src/gate_bodies.rs", "stage0-cold-start");
    assert_target!("builder/src/gate_bodies.rs", "recipe-checks");
    // #460: the four former tests/*.sh gate bodies became native gate_bodies fns.
    assert_target!("builder/src/gate_bodies.rs", "store-native-profile");
    assert_target!("builder/src/gate_bodies.rs", "sandbox-hardening");
    // Their deleted shell drivers are tombstoned to the gate that absorbed each.
    assert_target!("tests/store-native-profile.sh", "store-native-profile");
    assert_target!("tests/sandbox-hardening.sh", "sandbox-hardening");
    // The Rust td-recipe crate IS the package + spec surface (boa/TS retired): a
    // catalog edit runs recipe-rs and the package build gates.
    assert_target!("recipes/src/catalog.rs", "recipe-rs");
    // Recipes are one self-registering file each under src/recipes/ (issue #295);
    // the nested path must select the same gate (glob `*` crosses `/`).
    assert_target!("recipes/src/recipes/zlib-x86-64.rs", "recipe-rs");
    assert_target!("recipes/src/recipes/zlib-x86-64.rs", "recipe-checks");
    assert_target!("recipes/build.rs", "recipe-rs");
    assert_target!("recipes/Cargo.toml", "recipe-rs");
    // A recipe file can add, remove, or rename a `local_source`/
    // `local_source_trees` declaration, which moves a
    // seed/local-source-roster.txt row (re #469 local-source-roster split) —
    // this is the ONLY class of edit that selects the roster preflight; an
    // edit inside a staged tree itself must not (asserted throughout above).
    assert_preflight!("recipes/src/recipes/td-portal.rs", "local-source-roster");
    assert_preflight!("recipes/src/catalog.rs", "local-source-roster");
    assert_preflight!("seed/local-source-roster.txt", "local-source-roster");
    // A roster row change shifts what BOTH planners admit for that key, exactly
    // like a seed/seed-digests.txt row change — the build gates must run too
    // (found in review: this arm omitted them while its sibling arms did not).
    assert_target!("seed/local-source-roster.txt", "build-recipes");
    // The retired bootstrap-root manifest's deleting diff routes as the
    // digest table does.
    assert_preflight!("seed/bootstrap-root.txt", "cargo-test");
    assert_target!("seed/bootstrap-root.txt", "recipe-rs");
    assert_target!("seed/bootstrap-root.txt", "build-recipes");
    assert_target!("builder/src/gate_defs/207-recipe-rs.rs", "recipe-rs");
    // The td-builder build engine (its own src) rides the check-engine smoke.
    assert_target!("builder/src/main.rs", "check-engine");
    // The shared td-engine lib compiles INTO both bins, so an engine-source or
    // workspace-root manifest/lock change routes the UNION: check-engine (builder
    // side) AND recipe-rs + the package build gates (recipe side).
    assert_target!("engine/src/json.rs", "check-engine");
    assert_target!("engine/src/json.rs", "recipe-rs");
    assert_target!("td-inflate/src/gzip.rs", "check-engine");
    assert_target!("td-inflate/src/gzip.rs", "check");
    assert_preflight!("td-inflate/src/gzip.rs", "net-test");
    assert_preflight!("td-calendar/src/gregorian.rs", "net-test");
    assert_target!("td-calendar/src/gregorian.rs", "check-engine");
    assert_contains!("td-inflate/src/gzip.rs", "source extraction");
    assert_target!("td-inflate/src/gzip.rs", "recipe-checks");
    assert_contains!("td-inflate/src/gzip.rs", "target-static td-util");
    assert_preflight!("td-inflate/src/deflate.rs", "net-test");
    assert_preflight!("td-inflate/src/deflate.rs", "cargo-test");
    assert_target!("td-inflate/src/deflate.rs", "check");
    assert_target!("td-inflate/src/deflate.rs", "recipe-checks");
    assert_contains!("td-inflate/src/deflate.rs", "DEFLATE encoder");
    assert_preflight!("engine/src/ostree.rs", "net-test");
    assert_preflight!("engine/src/lib.rs", "net-test");
    // The three trees staged into td-net's seed are re-derived LIVE from the
    // checkout (re #469 local-source-roster split): an edit inside them
    // selects no local-source preflight.
    assert_no_preflight!("engine/src/lib.rs", "local-source-roster");
    assert_no_preflight!("engine/src/json.rs", "local-source-roster");
    assert_no_preflight!("td-inflate/src/gzip.rs", "local-source-roster");
    // A document under engine/ or td-boot/ matches no arm of theirs and falls
    // to the docs arm, which selects nothing. (net/'s own arm catches every
    // path beneath it first.)
    assert_no_preflight!("engine/README.md", "local-source-roster");
    assert_no_preflight!("engine/DESIGN.md", "local-source-roster");
    assert_no_preflight!("td-boot/README.md", "local-source-roster");
    assert_target!(
        "engine/tests/fixtures/flathub-firefox-154.commit.hex",
        "check-engine"
    );
    assert_target!(
        "engine/tests/fixtures/flathub-firefox-154.commit.hex",
        "recipe-rs"
    );
    assert_contains!(
        "engine/tests/fixtures/flathub-firefox-154.commit.hex",
        "is a td-engine test input"
    );
    // The premise the table rests on, pinned rather than asserted in a comment:
    // json.rs is target-included by NOTHING and still selects recipe-checks,
    // because it is a build gate. If that ever stops being true this line reds,
    // and the explicit selection beside the table stops being redundant.
    assert_target!("engine/src/json.rs", "recipe-checks");
    // One line per TARGET_INCLUDED_ENGINE_SOURCES entry, and deliberately NOT a
    // loop over that table: an assertion generated from the table compares the
    // code with itself and passes however the table is edited — which the first
    // draft of this did, and a verify-red probe caught. These needles are
    // written out by hand, so deleting an entry reds the line naming it.
    //
    // The NOTE is what they check, because it is the only rendered thing that
    // distinguishes a target-included source. `recipe-checks` is a build gate,
    // so the target assertions below hold for engine/src/json.rs too: they
    // guard that the gate is selected AT ALL, not that the table selected it.
    assert_preflight!("engine/src/sha256.rs", "cargo-test");
    assert_target!("engine/src/sha256.rs", "check-engine");
    assert_target!("engine/src/sha256.rs", "recipe-checks");
    assert_contains!("engine/src/principals.rs", "target-static td-firstboot");
    assert_contains!(
        "engine/src/render_node.rs",
        "target-static td-seatd and td-jail"
    );
    assert_contains!(
        "engine/src/workload_accounts.rs",
        "td-firstboot's workload account ledger"
    );
    assert_contains!(
        "engine/src/workload_accounts.rs",
        "td-login's workload accounts"
    );
    assert_contains!(
        "engine/src/workload_accounts.rs",
        "td-sandbox's sandbox names"
    );
    assert_contains!(
        "engine/src/workload_grants.rs",
        "td-firstboot's workload grant table seeding"
    );
    assert_contains!(
        "engine/src/workload_grants.rs",
        "td-jail's manifest admission"
    );
    assert_contains!("engine/src/ipc_namespace.rs", "target-static td-jail");
    assert_contains!(
        "engine/src/mount_identity.rs",
        "target-static td-authd's grant view publication"
    );
    assert_contains!("engine/src/sha256.rs", "target-static td-boot");
    assert_contains!("engine/src/sha256.rs", "td-crypto's test-only ES256 oracle");
    assert_contains!("engine/src/crc32.rs", "target-static td-install");
    assert_contains!("engine/src/crc32.rs", "target-static td-util");
    assert_contains!("engine/src/crc32.rs", "td-png's chunk CRCs");
    assert_contains!("td-inflate/src/gzip.rs", "td-png's image data");
    assert_contains!("engine/src/gpt.rs", "target-static td-install");
    assert_contains!("engine/src/gpt.rs", "target-static td-boot");
    assert_contains!("engine/src/crc32.rs", "target-static td-boot");
    assert_contains!("engine/src/fat.rs", "target-static td-install");
    assert_contains!("engine/src/cpio.rs", "target-static td-install");
    assert_contains!("engine/src/cpio.rs", "target-static td-boot");
    assert_contains!("engine/src/sha256.rs", "td-install (its live installation");

    assert_contains!("engine/src/flathub_app.rs", "td-software's status reader");
    assert_contains!("engine/src/flathub_app.rs", "target-static td-firstboot");
    assert_contains!("engine/src/flathub_app.rs", "td-sandbox's runtime names");
    assert_contains!(
        "engine/src/flathub_app.rs",
        "td-agent's workspace runtime names"
    );
    // The other half. Without it a table that matched EVERY engine source would
    // satisfy every line above, and the note would claim a target consumer for
    // control-plane-only code.
    assert_not_contains!("engine/src/json.rs", "target-static");
    // And the membership itself, written out independently of the table so the
    // two must be edited together. The lines above only catch an entry REMOVED,
    // or a table grown to match everything; this also catches one added quietly,
    // which for a routing table is the direction that decides which gate a
    // target binary's sources get.
    let expected_target_included = [
        "engine/src/principals.rs",
        "engine/src/render_node.rs",
        "engine/src/workload_accounts.rs",
        "engine/src/workload_grants.rs",
        "engine/src/ipc_namespace.rs",
        "engine/src/mount_identity.rs",
        "engine/src/sha256.rs",
        "engine/src/flathub_app.rs",
        "engine/src/crc32.rs",
        "td-alloc/src/lib.rs",
        "td-calendar/src/gregorian.rs",
        "td-inflate/src/gzip.rs",
        "engine/src/gpt.rs",
        "engine/src/cpio.rs",
        "engine/src/fat.rs",
    ];
    let actual_target_included: Vec<&str> = TARGET_INCLUDED_ENGINE_SOURCES
        .iter()
        .map(|(src, _)| *src)
        .collect();
    if actual_target_included != expected_target_included {
        fail(format!(
            "TARGET_INCLUDED_ENGINE_SOURCES membership changed: {actual_target_included:?}"
        ));
    }
    // And that each names a file that EXISTS. `map_path` never stats an engine
    // source, so a renamed or mistyped entry would quietly stop matching and
    // route its file as control-plane-only — the failure this table exists to
    // prevent, reached by typo. Comparing the table to the filesystem is not
    // the self-comparison the note assertions had to avoid.
    for (src, _) in TARGET_INCLUDED_ENGINE_SOURCES {
        if !root.join(src).is_file() {
            fail(format!(
                "{src} is in TARGET_INCLUDED_ENGINE_SOURCES but does not exist"
            ));
        }
    }
    // Every engine source a target-static crate `#[path]`-includes must ALSO be
    // staged by that crate's recipe, which builds from a hand-written file list
    // rather than from cargo. Those two lists are edited in different files and
    // nothing related them: an include added without its `WriteFile` compiles
    // here and fails only inside recipe-checks, an hour away. That is precisely
    // the loop the landing which added this was splitting itself in two to
    // avoid, so the correspondence is asserted rather than remembered.
    //
    // One row per source tree and recipe that stages it: a tree compiled into
    // several recipes (td-tpm's into td-secret, td-firstboot and td-boot) has a row for
    // each. td-install joined td-boot with the recipe that builds it, and a
    // crate MISSING from this roster is the failure it exists for — so the
    // roster is checked against the tree below.
    for (src_dir, recipe_path) in TARGET_STATIC_RECIPES {
        let mut sources = Vec::new();
        collect_rs_recursive(&root.join(src_dir), &mut sources);
        if sources.is_empty() {
            fail(format!(
                "{src_dir} has no .rs files to check against {recipe_path}"
            ));
            continue;
        }
        // Comment-stripped, and that is not tidiness: a recipe's own prose
        // explains what its `#[path]`-relative staging is FOR and names the
        // files while doing it, so a scan over raw text is satisfied by the
        // sentence that describes the staging rather than by the staging.
        let recipe = match std::fs::read_to_string(root.join(recipe_path)) {
            Ok(text) => strip_line_comments(&text),
            Err(e) => {
                fail(format!("cannot read {recipe_path}: {e}"));
                continue;
            }
        };
        // TEST-ONLY modules are not staged and must not be asked for: rustc
        // builds these recipes without `--test`, so a `#[cfg(test)] #[path]`
        // include is never compiled and its file has no business in the target
        // tree. Collected first because the property is INHERITED — the includes
        // inside a test-only module are test-only too, however they are written
        // there (td-vt's `vt_spec.rs` reaches `engine/src/sha256.rs`).
        let mut test_only: Vec<String> = Vec::new();
        for path in &sources {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            for (included, gated) in path_includes(&strip_line_comments(&text)) {
                if !gated {
                    continue;
                }
                if let Some(dir) = repo_relative_dir(root, path) {
                    if let Some(dest) = staged_destination(&dir, &included) {
                        test_only.push(dest);
                    }
                }
            }
        }
        for path in &sources {
            let Ok(text) = std::fs::read_to_string(path) else {
                continue;
            };
            let (Some(file_dir), Some(own)) =
                (repo_relative_dir(root, path), repo_relative(root, path))
            else {
                continue;
            };
            // A file reached only under `cfg(test)` is itself test-only.
            if test_only.iter().any(|t| *t == format!("{{src}}/{own}")) {
                continue;
            }
            for (included, gated) in path_includes(&strip_line_comments(&text)) {
                if gated {
                    continue;
                }
                let src_dir = file_dir.as_str();
                let included = included.as_str();
                // The staged DESTINATION, not the file's name. A recipe names
                // each source twice — `include_str!` to read it at compile time
                // and `WriteFile` to stage it — and only the second is what the
                // target build compiles, so a basename match is satisfied by the
                // `include_str!` of a file the recipe no longer stages. The
                // destination is also not a proxy for the requirement but IS it:
                // the include is RELATIVE, so it resolves only if the staged
                // tree mirrors the repository at exactly this path.
                let Some(want) = staged_destination(src_dir, included) else {
                    fail(format!(
                        "{} #[path]-includes {included}, which climbs above the \
                         repository root and cannot be staged",
                        path.display()
                    ));
                    continue;
                };
                if !recipe.contains(&want) {
                    fail(format!(
                        "{} #[path]-includes {included}, which {recipe_path} \
                         does not stage at {want} — the target build would \
                         fail in recipe-checks, not here",
                        path.display()
                    ));
                }
            }
        }
    }
    assert_target!("engine/Cargo.toml", "check-engine");
    assert_target!("engine/Cargo.toml", "recipe-rs");
    assert_target!("Cargo.toml", "check-engine");
    assert_target!("Cargo.toml", "recipe-rs");
    assert_target!("Cargo.lock", "check-engine");
    assert_target!("Cargo.lock", "recipe-rs");
    // Tombstones: the per-crate locks folded into the root Cargo.lock; a diff
    // deleting them routes to the same workspace check (not the No-mapping fallback).
    assert_target!("builder/Cargo.lock", "check-engine");
    assert_target!("builder/Cargo.lock", "recipe-rs");
    assert_target!("recipes/Cargo.lock", "check-engine");
    assert_target!("recipes/Cargo.lock", "recipe-rs");
    // The merged td-net gets the union of the former fetch/feed rules plus its
    // host unit-test preflight. No target gate builds the external-dependency
    // crate; main.rs still holds the warm-sources consumer smoked by the chain.
    assert_target!("net/Cargo.lock", "recipe-checks");
    assert_target!("net/src/main.rs", "recipe-checks");
    assert_target!("net/src/fetch.rs", "check");
    assert_target!("net/Cargo.toml", "check");
    assert_preflight!("net/src/ostree.rs", "net-test");
    assert_preflight!("net/src/infra/syntax.rs", "cargo-test");
    assert_preflight!("net/src/http.rs", "net-test");
    assert_preflight!("net/Cargo.toml", "net-test");
    assert_no_preflight!("net/src/fetchd.rs", "local-source-roster");
    assert_no_preflight!("net/Cargo.lock", "local-source-roster");
    assert_contains!(
        "net/src/ostree.rs",
        "td-builder gate-crates fmt --all\n  td-builder gate-crates net-test"
    );
    // td-kexec/src is include_str!'d into the target artifact, so a helper-source edit
    // rides the host cargo preflight AND is recorded against recipe-checks,
    // which statically links it via td-kexec-test.
    assert_target!("td-kexec/src/main.rs", "check");
    assert_target!("td-kexec/src/main.rs", "recipe-checks");
    assert_target!("td-btrfs-format/src/tree.rs", "recipe-checks");
    assert_preflight!("td-btrfs/src/mkfs.rs", "cargo-test");
    assert_target!("td-btrfs/src/mkfs.rs", "check");
    assert_target!("td-btrfs/src/mkfs.rs", "recipe-checks");
    assert_target!("td-btrfs/Cargo.lock", "recipe-checks");
    assert_target!("td-jail/src/main.rs", "check");
    assert_target!("td-jail/src/main.rs", "recipe-checks");
    assert_target!("td-jail/src/sys.rs", "check");
    assert_target!("td-jail/src/sys.rs", "recipe-checks");
    assert_preflight!("td-jail/src/transition.rs", "cargo-test");
    assert_target!("td-jail/Cargo.lock", "check");
    assert_target!("td-jail/Cargo.lock", "recipe-checks");
    assert_target!("td-busd/src/main.rs", "check");
    assert_target!("td-busd/src/main.rs", "recipe-checks");
    assert_preflight!("td-busd/src/wire.rs", "cargo-test");
    assert_preflight!("td-busd/src/message.rs", "cargo-test");
    // The interop corpus and its recorder ride the host cargo preflight, which
    // is what replays them. Regression pins rather than verified-red evidence:
    // `td-busd/*` already matches both, so these passed before the corpus
    // existed and would notice only a future narrowing of the matcher.
    assert_preflight!("td-busd/spec/libdbus-listnames.conversation", "cargo-test");
    assert_preflight!(
        "td-busd/spec/auth/external-successful.auth-script",
        "cargo-test"
    );
    assert_preflight!("td-busd/examples/dbus-capture.rs", "cargo-test");
    assert_target!("td-busd/Cargo.lock", "check");
    assert_target!("td-busd/Cargo.lock", "recipe-checks");
    assert_target!("td-portal/src/main.rs", "check");
    assert_target!("td-portal/src/main.rs", "recipe-checks");
    assert_preflight!("td-portal/src/settings.rs", "cargo-test");
    assert_preflight!("td-portal/default-settings.conf", "cargo-test");
    assert_target!("td-portal/Cargo.lock", "check");
    assert_target!("td-portal/Cargo.lock", "recipe-checks");
    // td-portal builds from `local_source_trees(&["td-secret", "td-busd",
    // "td-widgets", "engine", "td-ui"])`. That identity is re-derived LIVE
    // from the checkout by both td-recipe-eval and td-builder on every run
    // (re #469 local-source-roster split), so retained inputs in the portal
    // tree or a sibling seed tree select no local-source preflight — only a
    // declaration change (recipes/src/recipes/td-portal.rs) would.
    assert_no_preflight!("td-portal/src/main.rs", "local-source-roster");
    assert_no_preflight!("td-portal/Cargo.lock", "local-source-roster");
    assert_no_preflight!("td-busd/src/wire.rs", "local-source-roster");
    assert_no_preflight!("td-widgets/src/font.rs", "local-source-roster");
    assert_no_preflight!("td-compositor/DESIGN.md", "local-source-roster");
    assert_no_preflight!("td-secret/src/sys.rs", "local-source-roster");
    // td-ui joined the portal seed trees in 7(c); it is a portal sibling AND
    // a td-taskmgr/td-editor sibling, and every one of those identities is
    // re-derived live too.
    assert_no_preflight!("td-ui/src/lib.rs", "local-source-roster");
    assert_no_preflight!("td-widgets/src/chrome.rs", "local-source-roster");
    assert_no_preflight!("td-ui/Cargo.toml", "local-source-roster");
    assert_no_preflight!("td-ui/DESIGN.md", "local-source-roster");
    assert_no_preflight!("td-seatd/src/main.rs", "local-source-roster");
    // td-editor stages td-ui and td-widgets beside itself. Its own retained
    // inputs select no local-source preflight either, and the static link plus
    // the headless modes are proven by td-editor-test on recipe-checks.
    assert_no_preflight!("td-editor/src/main.rs", "local-source-roster");
    assert_no_preflight!("td-editor/Cargo.lock", "local-source-roster");
    assert_no_preflight!("td-editor/tests/replay.rs", "local-source-roster");
    assert_no_preflight!("td-editor/DESIGN.md", "local-source-roster");
    assert_target!("td-editor-model/src/number.rs", "recipe-checks");
    assert_preflight!("td-editor/src/main.rs", "cargo-test");
    assert_target!("td-editor/src/main.rs", "check");
    assert_target!("td-editor/src/main.rs", "recipe-checks");
    assert_target!("td-editor/Cargo.lock", "recipe-checks");
    // The installer window now has the same source-built static coverage.
    assert_no_preflight!("td-setup/src/window.rs", "local-source-roster");
    assert_target!("td-setup-model/src/review.rs", "recipe-checks");
    assert_preflight!("td-setup/src/window.rs", "cargo-test");
    assert_target!("td-setup/src/window.rs", "check");
    assert_target!("td-setup/src/window.rs", "recipe-checks");
    assert_target!("td-setup/Cargo.lock", "recipe-checks");
    assert_preflight!("td-audio/src/main.rs", "cargo-test");
    assert_preflight!("td-audio/src/sys.rs", "cargo-test");
    assert_preflight!("td-audio/src/pcm.rs", "cargo-test");
    assert_preflight!("td-audio/Cargo.lock", "cargo-test");
    assert_target!("td-audio/src/main.rs", "check");
    assert_target!("td-audio/src/main.rs", "recipe-checks");
    assert_target!("td-audio/Cargo.lock", "recipe-checks");
    assert_preflight!("td-power/src/lib.rs", "cargo-test");
    assert_target!("td-power/src/lib.rs", "recipe-checks");
    assert_preflight!("td-kvm-node/src/lib.rs", "cargo-test");
    assert_target!("td-kvm-node/src/lib.rs", "recipe-checks");
    assert_preflight!("td-profiler/src/main.rs", "cargo-test");
    assert_preflight!("td-profiler/src/perf.rs", "cargo-test");
    assert_preflight!("td-profiler/src/raw.rs", "cargo-test");
    assert_preflight!("td-profiler/Cargo.lock", "cargo-test");
    assert_preflight!("td-profiler/DESIGN.md", "cargo-test");
    assert_target!("td-profiler/src/main.rs", "check");
    assert_target!("td-profiler/src/main.rs", "recipe-checks");
    assert_target!("td-profiler/DESIGN.md", "check");
    assert_target!("td-profiler/DESIGN.md", "recipe-checks");
    // td-sh mirrors td-kexec: standalone std-only crate, main.rs include_str!'d into
    // its recipe, so host cargo preflight + the recipe-checks static-link proof.
    assert_target!("td-sh-syntax/src/pattern.rs", "check");
    assert_target!("td-sh-syntax/src/pattern.rs", "recipe-checks");
    assert_target!("td-sh/src/main.rs", "check");
    assert_target!("td-sh/src/main.rs", "recipe-checks");
    assert_target!("td-sh/src/lib.rs", "check");
    assert_target!("td-sh/src/lib.rs", "recipe-checks");
    assert_target!("td-sh/spec/smoke.test.sh", "check");
    assert_target!("td-sh/spec/smoke.test.sh", "recipe-checks");

    // td-news: a toolkit consumer staged as its own seed beside the trees it
    // draws through. Its staged identity is re-derived live, so retained
    // paths select no local-source preflight; the source takes the
    // cargo-test preflight and the realized-output proofs.
    assert_target!("td-news/src/main.rs", "check");
    assert_target!("td-news/src/main.rs", "recipe-checks");
    assert_target!("td-news/src/tui/window.rs", "recipe-checks");
    assert_target!("td-news/Cargo.toml", "recipe-checks");
    assert_preflight!("td-news/src/main.rs", "cargo-test");
    assert_preflight!("td-news/tests/cli_integration.rs", "cargo-test");
    assert_no_preflight!("td-news/src/main.rs", "local-source-roster");
    assert_no_preflight!("td-news/README.md", "local-source-roster");
    assert_no_preflight!("td-news/Cargo.lock", "local-source-roster");
    // td-mail: the same shape, the same routing.
    assert_target!("td-open/src/main.rs", "check");
    assert_target!("td-open/src/main.rs", "recipe-checks");
    assert_preflight!("td-open/src/main.rs", "cargo-test");
    assert_target!("td-mail/src/main.rs", "check");
    assert_target!("td-mail/src/main.rs", "recipe-checks");
    assert_target!("td-mail/src/tui/mod.rs", "recipe-checks");
    assert_target!("td-mail/Cargo.toml", "recipe-checks");
    assert_preflight!("td-mail/src/main.rs", "cargo-test");
    assert_preflight!("td-mail/tests/cli_integration.rs", "cargo-test");
    assert_no_preflight!("td-mail/src/main.rs", "local-source-roster");
    assert_no_preflight!("td-mail/README.md", "local-source-roster");
    assert_no_preflight!("td-mail/Cargo.lock", "local-source-roster");
    for path in [
        "td-alloc-std/src/hash_map.rs",
        "td-charset/src/lib.rs",
        "td-civil/src/lib.rs",
        "td-civil-std/src/lib.rs",
        "td-coverage/src/coverage.rs",
        "td-draw/src/lib.rs",
        "td-encoding/src/lib.rs",
        "td-fetch-client/src/lib.rs",
        "td-font/src/sfnt.rs",
        "td-html/src/lib.rs",
        "td-jpeg/src/lib.rs",
        "td-json/src/lib.rs",
        "td-keyboard/src/lib.rs",
        "td-widgets/src/lib.rs",
        "td-kv/src/lib.rs",
        "td-kv-format/src/lib.rs",
        "td-regex/src/lib.rs",
        "td-remote/src/lib.rs",
        "td-test-compositor/src/lib.rs",
        "td-toml/src/lib.rs",
        "td-url/src/lib.rs",
        "td-json/Cargo.toml",
        "td-toml/Cargo.toml",
        "td-kv/Cargo.lock",
    ] {
        assert_target!(path, "check");
        assert_target!(path, "recipe-checks");
        assert_preflight!(path, "cargo-test");
        assert_no_preflight!(path, "local-source-roster");
    }

    // td-install-vm-test: a standalone std-only crate staged as its own
    // seed, re-derived live: retained paths — the sources, the manifest and
    // lock — select no local-source preflight, and the source paths take
    // the static-link proof through recipe-checks.
    assert_target!("td-install-vm-test/src/main.rs", "check");
    assert_target!("td-install-vm-test/src/main.rs", "recipe-checks");
    assert_target!("td-install-vm-test/src/protocol.rs", "recipe-checks");
    assert_target!("td-install-vm-test/Cargo.toml", "recipe-checks");
    assert_preflight!("td-install-vm-test/src/main.rs", "cargo-test");
    assert_no_preflight!("td-install-vm-test/src/main.rs", "local-source-roster");
    assert_no_preflight!("td-install-vm-test/Cargo.lock", "local-source-roster");

    // td-txt mirrors td-sh: standalone std-only crate, main.rs + modules
    // include_str!'d into the recipe, corpus DATA under spec/ (including the
    // vendored GNU suites in the two subdirectories).
    assert_target!("td-awk/src/lib.rs", "recipe-checks");
    assert_preflight!("td-awk/tests/awk.rs", "cargo-test");
    assert_target!("td-txt-model/src/glob.rs", "check");
    assert_target!("td-txt-model/src/glob.rs", "recipe-checks");
    assert_target!("td-txt/src/main.rs", "check");
    assert_target!("td-txt/src/main.rs", "recipe-checks");
    assert_target!("td-txt/src/lib.rs", "check");
    assert_target!("td-txt/spec/grep-cli.test.txt", "check");
    assert_target!("td-txt/spec/gnu-sed/appquit.sed", "check");
    assert_target!("td-txt/spec/gnu-grep/bre.tests", "recipe-checks");
    assert_target!("td-util-model/src/model_memory.rs", "check");
    assert_target!("td-util-model/src/model_memory.rs", "recipe-checks");
    assert_target!("td-util/src/main.rs", "check");
    assert_target!("td-util/src/main.rs", "recipe-checks");
    assert_target!("td-util/src/ps.rs", "check");
    assert_target!("td-util/src/ps.rs", "recipe-checks");
    assert_target!("td-util/src/less.rs", "check");
    assert_target!("td-util/src/less.rs", "recipe-checks");
    // The crate's one unsafe surface and the module that owns the struct offsets.
    assert_target!("td-util/src/sys.rs", "check");
    assert_target!("td-util/src/sys.rs", "recipe-checks");
    assert_target!("td-util/src/term.rs", "check");
    assert_target!("td-util/src/term.rs", "recipe-checks");
    assert_target!("td-util/src/cat.rs", "check");
    assert_target!("td-util/src/cat.rs", "recipe-checks");
    assert_target!("td-util/src/fileattr.rs", "check");
    assert_target!("td-util/src/fileattr.rs", "recipe-checks");
    assert_target!("td-util/src/fileops.rs", "check");
    assert_target!("td-util/src/fileops.rs", "recipe-checks");
    assert_target!("td-util/src/printf.rs", "check");
    assert_target!("td-util/src/printf.rs", "recipe-checks");
    assert_target!("td-util/src/sleep.rs", "check");
    assert_target!("td-util/src/sleep.rs", "recipe-checks");
    assert_target!("td-util/src/test.rs", "check");
    assert_target!("td-util/src/test.rs", "recipe-checks");
    assert_target!("td-util/Cargo.lock", "check");
    assert_target!("td-util/Cargo.lock", "recipe-checks");
    // td-firstboot mirrors td-util: every source is include_str!'d into the
    // td-firstboot recipe and packed into system-x86-64 as a sysinit job, so host
    // cargo cargo-test preflight + the recipe-checks static-link/provisioning proof.
    assert_target!("td-firstboot/src/main.rs", "check");
    assert_target!("td-firstboot/src/main.rs", "recipe-checks");
    assert_target!("td-firstboot/src/mounts.rs", "check");
    assert_target!("td-firstboot/src/mounts.rs", "recipe-checks");
    assert_target!("td-firstboot/src/machineid.rs", "check");
    assert_target!("td-firstboot/Cargo.lock", "check");
    assert_target!("td-firstboot/Cargo.lock", "recipe-checks");
    assert_target!("td-firstboot/clippy.toml", "check");
    // seed-digests.txt no longer covers local sources (re #469 local-source-roster
    // split): it selects cargo-test + recipe-rs + the build gates, never the
    // roster preflight. The roster file's own row is asserted by the
    // seed/local-source-roster.txt cases above in this function.
    assert_no_preflight!("seed/seed-digests.txt", "local-source-roster");
    assert_preflight!("seed/seed-digests.txt", "cargo-test");
    // td-init mirrors td-util, including its confined syscall module: every source
    // is include_str!'d into the td-init recipe, so host cargo preflight
    // + the recipe-checks static-link proof.
    assert_target!("td-init/src/main.rs", "check");
    assert_target!("td-init/src/main.rs", "recipe-checks");
    assert_target!("td-init/src/sys.rs", "check");
    assert_target!("td-init/src/sys.rs", "recipe-checks");
    assert_target!("td-init/src/losetup.rs", "check");
    assert_target!("td-init/src/losetup.rs", "recipe-checks");
    assert_target!("td-init/src/devt.rs", "check");
    assert_target!("td-init/src/devt.rs", "recipe-checks");
    assert_target!("td-init/src/mknod.rs", "check");
    assert_target!("td-init/src/mknod.rs", "recipe-checks");
    assert_target!("td-init/src/syncfs.rs", "check");
    assert_target!("td-init/src/syncfs.rs", "recipe-checks");
    assert_target!("td-init/Cargo.lock", "check");
    assert_target!("td-init/Cargo.lock", "recipe-checks");
    // td-login mirrors td-init, confined syscall module included: every source is
    // include_str!'d into the td-login recipe, so the host cargo preflight
    // and the recipe-checks static-link proof both apply. THREAT-MODEL.md is normative —
    // the confinement tests assert what it says — so it routes with the sources.
    assert_target!("td-login/src/main.rs", "check");
    assert_target!("td-login/src/main.rs", "recipe-checks");
    assert_target!("td-login/src/creds.rs", "check");
    assert_target!("td-login/src/creds.rs", "recipe-checks");
    assert_target!("td-login/src/sys.rs", "check");
    assert_target!("td-login/src/sys.rs", "recipe-checks");
    // ...but THREAT-MODEL.md routes as DOCS, like every other `*.md` in the repo:
    // the confinement tests read the crate's SOURCE, so prose that no gate can check
    // is prose that reds nothing. Editing it alone is a documentation change; editing
    // what it specifies routes through the sources above.
    assert_no_target!("td-login/THREAT-MODEL.md", "check");
    assert_target!("td-login/Cargo.lock", "check");
    assert_target!("td-login/Cargo.lock", "recipe-checks");
    assert_preflight!("td-login/src/creds.rs", "cargo-test");
    // td-svc mirrors td-login's routing, unsafe surface included: every source is
    // include_str!'d into the td-svc recipe, so the host cargo preflight
    // and the recipe-checks static-link proof both apply. DESIGN.md is normative prose
    // and routes as docs, like td-login's THREAT-MODEL.md.
    assert_target!("td-svc-model/src/backoff.rs", "check");
    assert_target!("td-svc-model/src/backoff.rs", "recipe-checks");
    assert_target!("td-svc/src/main.rs", "check");
    assert_target!("td-svc/src/main.rs", "recipe-checks");
    assert_target!("td-svc/src/supervise.rs", "check");
    assert_target!("td-svc/src/supervise.rs", "recipe-checks");
    assert_target!("td-svc/src/procfs.rs", "check");
    assert_target!("td-svc/src/procfs.rs", "recipe-checks");
    // The syscall layer and its one caller-side module, named individually: these
    // are the crate's whole unsafe surface, and a routing change that stopped
    // covering them would stop running the confinement tests that hold it.
    assert_target!("td-svc/src/sys.rs", "check");
    assert_target!("td-svc/src/sys.rs", "recipe-checks");
    assert_preflight!("td-svc/src/sys.rs", "cargo-test");
    assert_target!("td-svc/src/cad.rs", "check");
    assert_target!("td-svc/src/cad.rs", "recipe-checks");
    assert_target!("td-svc/src/evict.rs", "check");
    assert_target!("td-svc/src/evict.rs", "recipe-checks");
    assert_target!("td-svc/src/logs.rs", "check");
    assert_target!("td-svc/src/logs.rs", "recipe-checks");
    assert_no_target!("td-svc/DESIGN.md", "check");
    assert_target!("td-svc/clippy.toml", "check");
    assert_target!("td-svc/Cargo.lock", "check");
    assert_target!("td-svc/Cargo.lock", "recipe-checks");
    assert_preflight!("td-svc/src/order.rs", "cargo-test");
    // The UI pair mirrors the target-static crates above. The compositor's sys.rs
    // assertion is the routing guard for its user-approved wl_shm unsafe exception.
    assert_target!(
        "td-install-plan/src/installation_protocol.rs",
        "recipe-checks"
    );
    assert_target!(
        "td-install-consent/src/installation_consent.rs",
        "recipe-checks"
    );
    assert_preflight!("td-install/src/main.rs", "cargo-test");
    assert_target!("td-install/src/main.rs", "check");
    // `td-install.rs` links this source statically for the target and
    // `td-install-test.rs` runs THAT binary over a real destination, so a
    // change here can break a target link or move a signature off its offset
    // with host cargo entirely green.
    assert_target!("td-install/src/main.rs", "recipe-checks");
    assert_preflight!("td-install/Cargo.lock", "cargo-test");
    assert_preflight!("td-install/Cargo.toml", "cargo-test");
    // Its `clippy.toml` is not configuration ABOUT the checks, it IS one: the
    // disallowed-path roster that keeps every filesystem call inside the
    // crate's two choke points lives there, so an edit to it has to run the
    // clippy leg that reads it.
    assert_preflight!("td-install/clippy.toml", "cargo-test");
    assert_target!("td-install/clippy.toml", "check");
    // Same shape one level up: `.cargo/config.toml` is not configuration ABOUT
    // the checks, it IS one — it names the runner that bounds every test
    // binary's memory, so an edit runs the tier whose attestation proves the
    // runner still applies.
    assert_preflight!(".cargo/config.toml", "cargo-test");
    assert_preflight!(".cargo/config.toml", "start-bootstrap");
    // recipe-rs is the ONLY tier that runs a musl-target cargo test, so it is
    // the only one that would catch a break confined to the musl runner entry.
    assert_target!(".cargo/config.toml", "recipe-rs");
    // The installer's own specification is documentation, as td-svc's and
    // td-compositor's are: the docs arm runs BEFORE the crate arm, so a spec
    // edit does not drag the crate's checks in behind it.
    assert_no_target!("td-install/DESIGN.md", "check");
    assert_target!("td-seatd/src/main.rs", "check");
    assert_target!("td-seatd/src/main.rs", "recipe-checks");
    assert_preflight!("td-seatd/src/main.rs", "cargo-test");
    assert_target!("td-seatd/Cargo.lock", "recipe-checks");
    assert_target!("td-compositor/src/main.rs", "check");
    assert_target!("td-compositor/src/main.rs", "recipe-checks");
    assert_target!("td-compositor/src/server.rs", "recipe-checks");
    assert_target!("td-compositor/src/sys.rs", "recipe-checks");
    assert_preflight!("td-compositor/src/sys.rs", "cargo-test");
    // The compositor mounts the terminal's record filter.
    assert_target!("td-vt/src/reportable.rs", "recipe-checks");
    assert_preflight!("td-vt/src/reportable.rs", "cargo-test");
    assert_target!("td-widgets/src/font.rs", "recipe-checks");
    assert_preflight!("td-widgets/src/font.rs", "cargo-test");
    assert_target!("td-widgets/src/font_data.rs", "recipe-checks");
    assert_preflight!("td-widgets/src/font_data.rs", "cargo-test");
    assert_target!("td-compositor/tools/import-unifont.rs", "recipe-checks");
    assert_preflight!("td-compositor/tools/import-unifont.rs", "cargo-test");
    // td-term's model and key encoder live in td-vt, its renderer in td-widgets
    // and its PTY mechanism in td-pty, whose consumers' target recipes they
    // change; td-pty's crate root is the only caller of its confined
    // terminal ioctls.
    assert_target!("td-vt/src/vt_keys.rs", "recipe-checks");
    assert_preflight!("td-vt/src/vt_keys.rs", "cargo-test");
    assert_target!("td-pty/src/lib.rs", "recipe-checks");
    assert_preflight!("td-pty/src/lib.rs", "cargo-test");
    assert_target!("td-pty/src/sys.rs", "recipe-checks");
    assert_preflight!("td-pty/src/sys.rs", "cargo-test");
    assert_target!("td-widgets/src/vt_render.rs", "recipe-checks");
    assert_preflight!("td-widgets/src/vt_render.rs", "cargo-test");
    // Rendered goldens route like the terminal corpus.
    assert_target!("td-widgets/spec/vt_render/renditions.ppm", "check");
    assert_preflight!("td-widgets/spec/vt_render/renditions.ppm", "cargo-test");
    assert_target!("td-vt/spec/vt/input.term", "check");
    assert_preflight!("td-vt/spec/vt/input.term", "cargo-test");
    assert_target!("td-ui/tools/import-libvterm.rs", "check");
    assert_preflight!("td-ui/tools/import-libvterm.rs", "cargo-test");
    assert_target!("td-vt/tools/libvterm-0.3.3.sources", "check");
    assert_preflight!("td-vt/tools/libvterm-0.3.3.sources", "cargo-test");
    assert_target!("td-vt/spec/vt/cursor.term", "check");
    assert_preflight!("td-vt/spec/vt/cursor.term", "cargo-test");
    // The terminal itself is a static target recipe with a realized-output
    // check, routed as td-photo is.
    assert_target!("td-term/src/main.rs", "check");
    assert_target!("td-term/src/app.rs", "recipe-checks");
    assert_preflight!("td-term/src/ready.rs", "cargo-test");
    assert_target!("td-term/Cargo.lock", "recipe-checks");
    for path in ["td-mux/src/server.rs", "td-mux-core/src/redraw.rs"] {
        assert_target!(path, "check");
        assert_target!(path, "recipe-checks");
        assert_preflight!(path, "cargo-test");
    }
    // The notebook as well: td-pass-test runs its static entry.
    assert_target!("td-pass/src/window.rs", "check");
    assert_target!("td-pass/src/app/mod.rs", "recipe-checks");
    assert_preflight!("td-pass/src/backend.rs", "cargo-test");
    assert_target!("td-pass/Cargo.lock", "recipe-checks");
    // SSH as well: td-ssh-test's real logins.
    assert_target!("td-ssh/src/conn.rs", "check");
    assert_target!("td-ssh/src/server/monitor.rs", "recipe-checks");
    assert_preflight!("td-ssh/src/client.rs", "cargo-test");
    assert_target!("td-ssh/Cargo.lock", "recipe-checks");
    assert_target!("td-ssh-interop/src/main.rs", "recipe-checks");
    assert_preflight!("td-ssh-interop/src/main.rs", "cargo-test");
    // The application manager as well: td-software-test runs its text
    // modes.
    assert_target!("td-software-model/src/lib.rs", "recipe-checks");
    assert_preflight!("td-software/src/app.rs", "cargo-test");
    assert_target!("td-software/src/worker.rs", "check");
    assert_target!("td-software/Cargo.lock", "recipe-checks");
    // The sound panel as well: td-mixer-test runs its headless modes.
    assert_target!("td-mixer-model/src/lib.rs", "recipe-checks");
    assert_preflight!("td-mixer/src/app.rs", "cargo-test");
    assert_target!("td-mixer/src/worker.rs", "check");
    assert_target!("td-mixer/Cargo.lock", "recipe-checks");
    // The disk usage analyzer as well: td-dua-test runs its headless modes.
    assert_target!("td-dua/src/window.rs", "check");
    assert_target!("td-dua/src/treemap.rs", "recipe-checks");
    assert_target!("td-disks-model/src/table.rs", "recipe-checks");
    assert_target!("td-dua-model/src/lib.rs", "recipe-checks");
    assert_preflight!("td-dua/src/scan.rs", "cargo-test");
    assert_target!("td-dua/Cargo.lock", "recipe-checks");
    assert_target!("td-compositor/Cargo.lock", "recipe-checks");
    assert_no_target!("td-compositor/DESIGN.md", "check");
    assert_preflight!("start", "shell-syntax");
    assert_preflight!("start", "start-bootstrap");
    assert_preflight!("tests/start.sh", "shell-syntax");
    assert_preflight!("tests/start.sh", "start-bootstrap");
    assert_preflight!("build-vm", "shell-syntax");
    assert_preflight!("build-vm", "start-bootstrap");
    assert_preflight!("build-iso", "shell-syntax");
    assert_preflight!("build-iso", "start-bootstrap");
    assert_preflight!("build-server-image", "shell-syntax");
    assert_preflight!("build-server-image", "start-bootstrap");
    assert_preflight!("test-iso", "shell-syntax");
    assert_preflight!("test-iso", "start-bootstrap");
    assert_preflight!("publish", "shell-syntax");
    assert_preflight!("publish", "start-bootstrap");
    assert_preflight!("host-preflight.sh", "shell-syntax");
    assert_preflight!("host-preflight.sh", "start-bootstrap");
    assert_preflight!("install-fonts", "shell-syntax");
    assert_preflight!("install-fonts", "host-run-entry");
    assert_preflight!("install-apps", "shell-syntax");
    assert_preflight!("install-apps", "host-run-entry");
    assert_preflight!("tests/host-run.sh", "shell-syntax");
    assert_preflight!("tests/host-run.sh", "host-run-entry");
    // td-netd/src is include_str!'d into the target artifact (its recipe AND packed
    // into system-x86-64), so a helper-source edit rides the host cargo preflight
    // AND is recorded against recipe-checks, which statically links + shape-asserts
    // it via td-netd-test.
    assert_target!("td-netd/src/main.rs", "check");
    assert_target!("td-netd/src/main.rs", "recipe-checks");
    assert_target!("td-netd/Cargo.toml", "check");
    assert_target!("td-netd/Cargo.toml", "recipe-checks");
    assert_target!("td-boot/src/main.rs", "check");
    assert_target!("td-boot/src/main.rs", "recipe-checks");
    assert_no_preflight!("td-boot/src/main.rs", "local-source-roster");
    assert_no_preflight!("td-boot/src/protocol.rs", "local-source-roster");
    assert_no_preflight!("td-fs/src/real_file.rs", "local-source-roster");
    assert_preflight!("td-primitives/src/ec.rs", "net-test");
    assert_preflight!("td-primitives/src/ec.rs", "cargo-test");
    assert_target!("td-primitives/src/ec.rs", "recipe-checks");
    assert_preflight!("td-tls-provider/src/lib.rs", "net-test");
    assert_preflight!("td-tls-provider/src/lib.rs", "cargo-test");
    assert_target!("td-tls-provider/src/lib.rs", "recipe-checks");
    assert_preflight!(
        "td-tls-provider/tests/fixtures/account-ca/server.pem",
        "net-test"
    );
    assert_no_preflight!("td-tls-provider/src/lib.rs", "local-source-roster");
    // td-net's HTTP/1.1 codec and its URL parser reach td-net's own suite.
    assert_preflight!("td-fetch-protocol/src/protocol.rs", "net-test");
    assert_preflight!("td-fetch-protocol/src/protocol.rs", "cargo-test");
    assert_target!("td-fetch-protocol/src/protocol.rs", "recipe-checks");
    assert_preflight!("td-h1/src/chunked.rs", "net-test");
    assert_preflight!("td-h1/src/chunked.rs", "cargo-test");
    assert_target!("td-h1/src/chunked.rs", "recipe-checks");
    assert_preflight!("td-h1/Cargo.toml", "net-test");
    assert_no_preflight!("td-h1/src/chunked.rs", "local-source-roster");
    // So does its HTTP/2 codec.
    assert_preflight!("td-h2/src/client.rs", "net-test");
    assert_preflight!("td-h2/src/client.rs", "cargo-test");
    assert_target!("td-h2/src/client.rs", "recipe-checks");
    assert_preflight!("td-h2/Cargo.toml", "net-test");
    assert_no_preflight!("td-h2/src/client.rs", "local-source-roster");
    assert_preflight!("td-url/src/lib.rs", "net-test");
    assert_preflight!("td-url/src/lib.rs", "cargo-test");
    assert_no_preflight!("td-url/DESIGN.md", "net-test");
    assert_target!("td-boot/Cargo.toml", "check");
    assert_target!("td-boot/Cargo.toml", "recipe-checks");
    // protocol.rs is the deployment contract the recipes and td-install
    // compile: the td-boot rule's recipe checks cover it, and td-net no longer
    // includes it.
    assert_target!("td-boot/src/protocol.rs", "check");
    assert_target!("td-boot/src/protocol.rs", "recipe-checks");
    assert_preflight!("td-boot/src/protocol.rs", "cargo-test");
    assert_no_preflight!("td-boot/src/protocol.rs", "net-test");
    // td-net `#[path]`-includes td-fs, and without the chain targets an edit
    // here that breaks only td-net would compile td-boot and td-install and
    // build no net at all.
    assert_target!("td-fs/src/real_file.rs", "check");
    assert_target!("td-fs/src/real_file.rs", "recipe-checks");
    assert_preflight!("td-fs/src/real_file.rs", "cargo-test");
    assert_preflight!("td-fs/src/real_file.rs", "net-test");
    assert_preflight!("td-fs/src/replace.rs", "net-test");
    // The crate root is in td-net's staged tree too, so it routes the same.
    assert_target!("td-fs/src/lib.rs", "check");
    // td-review is a static target recipe packed into the image: its source
    // takes the host suite (the only tier for its git-driving tests) and the
    // static-link proof through recipe-checks.
    for path in [
        "td-review/src/main.rs",
        "td-review/src/land.rs",
        "td-review/tests/land.rs",
        "td-review/Cargo.toml",
        "td-review/Cargo.lock",
        "td-settings/src/services.rs",
        "td-settings/Cargo.lock",
    ] {
        assert_preflight!(path, "cargo-test");
        assert_target!(path, "recipe-checks");
        assert_target!(path, "check");
    }
    // td-agent likewise: a static target recipe with a realized-output check,
    // td-agent-test (td-agent/DESIGN.md §17).
    for path in [
        "td-agent/src/main.rs",
        "td-agent/src/window.rs",
        "td-agent/tests/model_client.rs",
        "td-agent/Cargo.toml",
        "td-agent/Cargo.lock",
    ] {
        assert_preflight!(path, "cargo-test");
        assert_target!(path, "recipe-checks");
        assert_target!(path, "check");
    }
    // The recipe graph cannot read a host-side crate: selecting it for td-vm
    // buys nothing and costs the hours that make a pre-push check get skipped.
    for path in [
        "td-vm/src/bin/td-vm.rs",
        "td-vm/src/bin/td-vm-git.rs",
        "td-vm/src/bin/td-vm-registrar.rs",
        "td-vm/src/vm_registrar_sys.rs",
        "td-vm/tests/vm_git.rs",
        "td-vm/Cargo.toml",
        "td-vm/Cargo.lock",
        "td-nocloud/src/seed.rs",
        "td-nocloud/Cargo.toml",
    ] {
        assert_preflight!(path, "cargo-test");
        assert_no_target!(path, "recipe-checks");
        assert_no_target!(path, "check");
    }
    for path in [
        "td-forge/src/main.rs",
        "td-forge/Cargo.toml",
        "td-forge/Cargo.lock",
        "td-git/src/lib.rs",
        "td-git/Cargo.toml",
        "td-git/Cargo.lock",
    ] {
        assert_preflight!(path, "cargo-test");
        assert_target!(path, "recipe-checks");
        assert_target!(path, "check");
    }
    // Its integration tests are not staged into the forge target.
    for path in ["td-forge/tests/client.rs", "td-forge/tests/support/mod.rs"] {
        assert_preflight!(path, "cargo-test");
        assert_no_target!(path, "recipe-checks");
        assert_no_target!(path, "check");
    }
    // No earlier arm shadows the rule for a listed tree.
    for tree in td_engine::local_source::TESTS_EXCLUDED_TREES {
        let path =
            allocation::format_in(admission, format_args!("{tree}/tests/x.rs")).unwrap_or_default();
        assert_preflight!(path.as_str(), "cargo-test");
        assert_no_target!(path.as_str(), "recipe-checks");
        assert_no_target!(path.as_str(), "check");
    }
    // Elsewhere in the tree a tests directory is staged.
    assert_target!("td-forge/src/tests/x.rs", "recipe-checks");
    for path in [
        "td-pinentry/src/main.rs",
        "td-pinentry/src/assuan.rs",
        "td-pinentry/tests/control_process.rs",
        "td-pinentry/Cargo.toml",
        "td-pinentry/Cargo.lock",
    ] {
        assert_preflight!(path, "cargo-test");
        assert_no_target!(path, "recipe-checks");
        assert_no_target!(path, "check");
    }
    // td-web is a static target recipe packaged as `web`, routed as td-news
    // is; its staged identity is re-derived live, so no local-source
    // preflight.
    for path in [
        "td-web/src/main.rs",
        "td-web/src/app.rs",
        "td-web/Cargo.toml",
        "td-web/Cargo.lock",
    ] {
        assert_preflight!(path, "cargo-test");
        assert_target!(path, "recipe-checks");
        assert_target!(path, "check");
        assert_no_preflight!(path, "local-source-roster");
        // A browser edit boots nothing: the td-vmm oracles stay main's.
        assert_no_target!(path, crate::integration::GOAL);
        if boot_path(path) {
            fail(format!("{path}: td-web must not be on the boot path"));
        }
    }
    // The record fixture is read by the builder AND td-review suites; the one
    // cargo-test preflight runs both, and it must not escalate to the full check.
    assert_preflight!("tests/review-record.cases", "cargo-test");
    assert_preflight!("auto-land.policy", "cargo-test");
    assert_no_target!("tests/review-record.cases", "check");
    // Recipe-owned source pins route through the recipe-engine gate and the build gates.
    assert_target!("recipes/src/source_pins.rs", "recipe-rs");
    assert_target!("recipes/src/source_pins.rs", "recipe-checks");
    // The td-builder build engine validates on the check-engine SMOKE tier.
    assert_target!("builder/src/sandbox.rs", "check-engine");
    assert_branch_policy!("builder/src/main.rs", "the full check would be waived");
    assert_branch_policy!("builder/src/sandbox.rs", "the full check would be waived");
    assert_branch_policy!("builder/Cargo.toml", "the full check would be waived");
    // The loop spine and unmapped paths have no focused gate to name, so they
    // escalate to the whole behavioral tier.
    assert_runs!("builder/src/gates.rs", "check");
    assert_branch_policy!("builder/src/gates.rs", "the full check would be waived");
    assert_runs!("new/unmapped.file", "check");
    assert_preflight!("new/tree/src/lib.rs", "cargo-test");
    assert_branch_policy!("new/unmapped.file", "the full check would be waived");
    assert_runs!("recipes/src/source_pins.rs", "recipe-rs");
    assert_runs!("recipes/src/catalog.rs", "recipe-rs");

    // The heal primitive's behavioral test runs in the `heal-revert`
    // preflight, not on GitHub, which only mirrors main from the forge:
    // editing the primitive or its test selects it (the dev host has git;
    // the loop sandbox does not).
    assert_contains!("ci/revert-suspect.sh", "sh tests/heal-revert.sh");
    assert_contains!("tests/heal-revert.sh", "sh tests/heal-revert.sh");
    assert_contains!("start", "sh tests/start.sh");
    assert_contains!("tests/start.sh", "sh tests/start.sh");

    failures
}

// ---------------------------------------------------------------------------
// CLI.
// ---------------------------------------------------------------------------

/// git's lines, or `None` if the command failed — for the queries whose empty
/// answer would otherwise be indistinguishable from success with no results.
fn git_lines_checked(root: &Path, args: &[&str]) -> Option<Vec<String>> {
    let out = Command::new("git")
        .args(args)
        .current_dir(root)
        .output()
        .ok()?;
    out.status.success().then(|| {
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::to_string)
            .collect()
    })
}

pub(crate) fn git_ok(root: &Path, args: &[&str]) -> bool {
    Command::new("git")
        .args(args)
        .current_dir(root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// The repo root: in `repo`, engine-side, since the run record every
/// invocation writes resolves it too (see `engine_set`). Re-exported so
/// `ready` keeps this module as its one import.
pub(crate) use crate::repo::resolve_root;

pub(crate) fn no_std_cli(admission: &allocation::Alloc, args: &[String]) -> ExitCode {
    const USAGE: &str = "usage: td-builder no-std [--manifest-path td-CRATE/Cargo.toml]";
    let selected = match args {
        [] => None,
        [help] if help == "--help" || help == "-h" => {
            use std::io::Write;
            let mut out = std::io::stdout().lock();
            return match writeln!(out, "{USAGE}").and_then(|()| out.flush()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => {
                    eprintln!("td-builder no-std: writing help: {e}");
                    ExitCode::FAILURE
                }
            };
        }
        [flag, manifest] if flag == "--manifest-path" => {
            let Some(name) = manifest.strip_suffix("/Cargo.toml") else {
                eprintln!("{USAGE}");
                return ExitCode::from(2);
            };
            Some(name)
        }
        _ => {
            eprintln!("{USAGE}");
            return ExitCode::from(2);
        }
    };
    match no_std::run(admission, &resolve_root(), selected) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("td-builder no-std: {}", error_text(&e));
            ExitCode::FAILURE
        }
    }
}

/// The unit tests a crate's fixture build runs when not all of them. The
/// feature changes one function of td-agent's `key.rs`, as a test there
/// holds, so its ordinary run has the others already.
fn fixture_units(krate: &str) -> Option<&'static str> {
    (krate == "td-agent").then_some("key::")
}

fn native_compositor(
    admission: &allocation::Alloc,
    root: &Path,
    view: Option<&Path>,
    manifest: &str,
    tool: &crate::native_tests::Compositor,
    capture: Option<crate::native_tests::Preflight<'_>>,
) -> Result<(), String> {
    let roster = discover_gate_crates(root)?;
    let krate = roster
        .iter()
        .find(|k| manifest == format!("{}/Cargo.toml", k.name))
        .ok_or("manifest is not a known roster crate")?;
    if !krate.native_compositor_tests {
        return Err("manifest does not declare native-compositor-tests".into());
    }
    if !roster.iter().any(|k| k.name == "td-compositor") {
        return Err("native tests require the td-compositor roster crate".into());
    }
    tool.run(
        admission,
        root,
        view,
        manifest,
        krate.trusted_test_root,
        krate
            .native_fixture_feature
            .as_deref()
            .map(|feature| (feature, fixture_units(&krate.name))),
        capture,
    )
}

/// `gate-crates locks|cargo-cmds|names` — the gate roster, derived.
///
pub(crate) fn gate_crates_cli(
    admission: &td_engine::allocation::Alloc,
    args: &[String],
) -> ExitCode {
    let fail = |msg: &str| {
        let msg = error_text(msg);
        eprintln!("td-builder: gate-crates: {msg}");
        ExitCode::FAILURE
    };
    let root = resolve_root();
    match args {
        [op] if op == "net-test" => match run_net_test(admission, &root) {
            Ok(code) => code,
            Err(e) => fail(&e),
        },
        [op] if op == "warm-native" => match crate::check_loop::warm_native(&root) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        },
        [op] if op == "allocation-inventory" => match crate::allocation_guard::render(&root) {
            Ok(text) => {
                print!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => fail(&e),
        },
        [op] if op == "allocations" => match crate::allocation_guard::check(&root) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        },
        [op] if op == "locks" => {
            if let Err(e) = crate::allocation_guard::check(&root) {
                return fail(&e);
            }

            let locks = match dependency_free_locks(&root) {
                Ok(locks) => locks,
                Err(e) => return fail(&e),
            };
            // Belt-and-braces: `discover_gate_crates` already refuses an empty
            // roster, and this list always carries the workspace root lock. It
            // is here so a future change to either cannot make this arm report
            // success over nothing.
            if locks.is_empty() {
                return fail("the derived roster is empty — it cannot be");
            }
            for (lock, members) in &locks {
                if let Err(e) = assert_dependency_free(&root, lock, members) {
                    return fail(&e);
                }
            }
            println!(
                "{} lock(s) verified against their named dependency policies",
                locks.len()
            );
            ExitCode::SUCCESS
        }
        [op, all] if op == "fmt" && all == "--all" => match check_format(&root, false) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => fail(&e),
        },
        [op, all, write] if op == "fmt" && all == "--all" && write == "--write" => {
            match check_format(&root, true) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op] if op == "cargo-cmds" => match cargo_test_cmds_all(admission, &root) {
            Ok(cmds) if !cmds.is_empty() => {
                for cmd in cmds {
                    println!("{}", cmd.line);
                }
                ExitCode::SUCCESS
            }
            Ok(_) => fail("the derived command list is empty — it cannot be"),
            Err(e) => fail(&e),
        },
        [op, action, flag, manifest] if op == "crypto-cargo" && flag == "--manifest-path" => {
            // The same manifest/config policy applies to direct wrapper calls.
            if let Err(e) = dependency_free_locks(&root) {
                return fail(&e);
            }
            let view = std::env::var_os(crate::host_bin::VIEW_ENV).map(PathBuf::from);
            let view = view.as_deref().unwrap_or(&root);
            match crate::crypto_build::run(&root, view, action, manifest) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op, flag, archive] if op == "crypto-musl-notice" && flag == "--archive" => {
            match crate::crypto_musl::prepare(&root, Path::new(archive)) {
                Ok(path) => {
                    println!("{}", path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e),
            }
        }
        [op, flag, archives] if op == "crypto-portable-prepare" && flag == "--archives" => {
            match crate::crypto_portable::prepare(&root, Path::new(archives)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op, flag, archives, arch_flag, arch]
            if op == "crypto-portable-prepare" && flag == "--archives" && arch_flag == "--arch" =>
        {
            match crate::crypto_musl::Architecture::parse(arch).and_then(|architecture| {
                crate::crypto_portable::prepare_architecture(
                    &root,
                    Path::new(archives),
                    architecture,
                )
            }) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op] if op == "crypto-portable-runtime-inner" => {
            match crate::crypto_isolated::runtime_inner() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op, flag, artifact] if op == "crypto-portable-leakage" && flag == "--artifact" => {
            match crate::crypto_isolated::leakage(&root, Path::new(artifact)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op] if op == "crypto-portable-build-inner" => {
            match crate::crypto_isolated::build_inner() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op] if op == "crypto-portable-cross-build-inner" => {
            match crate::crypto_isolated::cross_build_inner() {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        [op, flag, archives] if op == "crypto-portable-cross-build" && flag == "--archives" => {
            if let Err(e) = crate::crypto_build::validate(&root, "td-mta")
                .and_then(|()| crate::check_loop::host_crypto_crates(&root))
            {
                return fail(&e);
            }
            match crate::crypto_isolated::cross_build(&root, Path::new(archives)) {
                Ok(path) => {
                    println!("aarch64 cross-compiled artifact: {}", path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e),
            }
        }
        [op, flag, archives] if op == "crypto-portable-build" && flag == "--archives" => {
            if let Err(e) = crate::crypto_build::validate(&root, "td-mta")
                .and_then(|()| crate::check_loop::host_crypto_crates(&root))
            {
                return fail(&e);
            }
            match crate::crypto_isolated::build(&root, Path::new(archives)) {
                Ok(path) => {
                    println!("{}", path.display());
                    ExitCode::SUCCESS
                }
                Err(e) => fail(&e),
            }
        }
        [op] if op == "names" => match gate_crate_names(&root) {
            Ok(names) if !names.is_empty() => {
                println!("{}", names.join(", "));
                ExitCode::SUCCESS
            }
            Ok(_) => fail("the derived roster is empty — it cannot be"),
            Err(e) => fail(&e),
        },
        [op, flag, manifest] if op == "native-compositor" && flag == "--manifest-path" => {
            match native_compositor(admission, &root, None, manifest, &Default::default(), None) {
                Ok(()) => ExitCode::SUCCESS,
                Err(e) => fail(&e),
            }
        }
        _ => {
            eprintln!("usage: td-builder gate-crates locks|allocations|allocation-inventory");
            eprintln!("       td-builder gate-crates cargo-cmds");
            eprintln!("       td-builder gate-crates fmt --all [--write]");
            eprintln!("       td-builder gate-crates net-test");
            eprintln!("       td-builder gate-crates warm-native");
            eprintln!("       td-builder gate-crates names");
            eprintln!("       td-builder gate-crates crypto-cargo test|clippy|build --manifest-path CRATE/Cargo.toml");
            eprintln!(
                "       td-builder gate-crates crypto-cargo perf --manifest-path td-crypto/Cargo.toml"
            );
            eprintln!(
                "       td-builder gate-crates crypto-musl-notice --archive musl-1.2.5.tar.gz"
            );
            eprintln!("       td-builder gate-crates crypto-portable-prepare --archives DIRECTORY [--arch x86_64|aarch64]");
            eprintln!("       td-builder gate-crates crypto-portable-build --archives DIRECTORY");
            eprintln!(
                "       td-builder gate-crates crypto-portable-cross-build --archives DIRECTORY"
            );
            eprintln!("       td-builder gate-crates crypto-portable-leakage --artifact DIRECTORY");
            eprintln!(concat!(
                "       td-builder gate-crates native-compositor ",
                "--manifest-path CRATE/Cargo.toml"
            ));
            // 2 for "typed wrong", as `text_cli` does — a failed CHECK is 1,
            // and the gate script must be able to tell them apart.
            ExitCode::from(2)
        }
    }
}

fn sort_unique(mut v: Vec<String>) -> Vec<String> {
    v.retain(|s| !s.is_empty());
    v.sort();
    v.dedup();
    v
}

/// Run the loop entry — THIS binary's `check` subcommand (check.sh is retired;
/// the td programs are called directly, #318).
/// `td-builder check <targets>`, with the recipe-checks scope on its
/// environment where the change has one: the same `check_scope` the dry run
/// printed, over the same paths.
fn run_self_check(root: &Path, selection: &Selection, changed: &[String]) -> i32 {
    self_check_command(root, selection, changed)
        .and_then(|mut cmd| cmd.status().ok())
        .and_then(|s| s.code())
        .unwrap_or(1)
}

/// Whether the `td-builder check` `cmd` runs would run the Cargo preflight
/// itself (a `check` goal no branch preflight disabled it for), or its plan
/// cannot be read.
fn check_runs_cargo(cmd: &Command, targets: &[String]) -> bool {
    let set = cmd
        .get_envs()
        .find_map(|(key, value)| (key == "TD_CHECK_DISABLE").then_some(value));
    let ambient = std::env::var_os("TD_CHECK_DISABLE");
    let disabled = set.unwrap_or(ambient.as_deref());
    disabled
        .map_or(Some(""), std::ffi::OsStr::to_str)
        .is_none_or(|disabled| {
            crate::gates::preparation(targets, disabled).map_or(true, |plan| plan.cargo)
        })
}

/// The `td-builder check` that runs the selected targets.
fn self_check_command(root: &Path, selection: &Selection, changed: &[String]) -> Option<Command> {
    let targets = &selection.targets;
    let me = std::env::current_exe().ok()?;
    let mut cmd = Command::new(&me);
    // --resume: a gate that passed on this exact content, under this exact
    // gate runner, is not run again — a run stopped and restarted after an
    // amend that changed only a message keeps what it finished.
    // TD_CHECK_FULL still runs everything.
    cmd.arg("check")
        .arg("--resume")
        .args(targets)
        .current_dir(root);
    if let Some(id) = crate::check_timing::id() {
        let mut buf = [0; 40];
        if let Ok(value) = allocation::format_into(&mut buf, format_args!("{id}")) {
            cmd.env(crate::check_timing::ID_ENV, value);
        }
    }
    // The branch already ran its path-selected Cargo commands. Don't
    // request the full roster again or give the narrowed run a gate pass.
    if selection.preflights.iter().any(|p| p == "cargo-test") {
        let mut disabled = std::env::var_os("TD_CHECK_DISABLE").unwrap_or_default();
        disabled.push(" cargo-test");
        cmd.env("TD_CHECK_DISABLE", disabled);
    }
    // The child's scope is this run's or none: one exported by the caller's
    // shell must not outlive a change that has left the roster.
    cmd.env_remove(crate::check_loop::CHECK_SCOPE_ENV);
    if let Some(scope) = check_scope(root, changed, targets) {
        cmd.env(crate::check_loop::CHECK_SCOPE_ENV, scope.join(" "));
    }
    // A branch run: an engine-only recipe check is left to main-integration.
    // What the branch changes of a check's content, a seed's row included,
    // is in components that never defer. Forge mode weighs deferral against main's passes alone, and imports none yet.
    cmd.env_remove(td_engine::exit::CHECK_DEFER_ENV);
    if !crate::forge_manifest::active() {
        cmd.env(td_engine::exit::CHECK_DEFER_ENV, "1");
    }
    Some(cmd)
}

fn run_shell(root: &Path, script: &str) -> i32 {
    Command::new("sh")
        .env_remove(crate::check_timing::ID_ENV)
        .arg("-c")
        .arg(script)
        .current_dir(root)
        .status()
        .ok()
        .and_then(|s| s.code())
        .unwrap_or(1)
}

/// Run the cargo commands as one group per manifest — the workspace's and
/// each crate's — and one of every `no-std` check, several groups at a
/// time. The commands were one serial list, and each cargo run left most of
/// the machine idle: a crate's suite builds one crate and runs a few
/// hundred tests, and there are nineteen of them after the workspace's. The
/// groups are independent, each with its own target directory except the
/// crypto-cargo groups, which share one: Cargo's
/// build lock serializes their builds, and crypto_build.rs keeps what they
/// build identical. So they run beside each other; within a group the order
/// holds and the first failure ends it, since clippy after a failed test is
/// noise, while every group runs to its end so one red crate does not hide
/// another. The `no-std` checks stand alone, so none ends their group. The
/// exit code is the first non-zero one in table order.
///
/// Except in Forge's live log, output is printed whole as each finishes, on
/// stdout under a lock, so four builds cannot interleave line by line and a
/// redirect keeps each block whole; a start line names each command as it
/// begins so a long build is not a silent one. Each cargo gets a share of the
/// run's build jobs — the caller's `CARGO_BUILD_JOBS` when it set one, the
/// CPUs otherwise, split as `cargo_group_plan` says and shared between the
/// lanes (`shared_jobs`); the test harnesses still take every thread, and
/// the kernel shares them.
///
/// A command that passed before, on this host's toolchain and td-builder,
/// on content that differs from this content only in paths that do not
/// select it, is not run again (`shared_preflight_passes`): a `ready`
/// stopped to amend a message keeps the suites it had finished, and a
/// worktree keeps every leg a worktree on the host passed over the files
/// that leg reads. Before a command runs its tree is marked failed for it,
/// and again if it reds, so no earlier pass answers for that content; a
/// pass is recorded only on unchanged content, and TD_CHECK_FULL runs every
/// one. `beside` is what the check targets running beside the preflights
/// take.
/// Forge mode, like TD_CHECK_FULL, answers no command from the journal.
fn run_cargo_groups(
    admission: &allocation::Alloc,
    root: &Path,
    cmds: &[CargoLeg],
    beside: Beside<'_>,
) -> i32 {
    use crate::check_memory::{borrow_alone, borrow_beside_targets, borrow_spare};
    let guest = crate::stage0::forge_mode();
    let loans = |tokens| crate::check_memory::most_loans(tokens, beside.jobs > 0);
    let borrow = |tokens, loans| match (guest, beside.running()) {
        (true, true) => borrow_beside_targets(tokens, loans),
        (true, false) => borrow_alone(tokens),
        (false, _) => borrow_spare(tokens),
    };
    run_cargo_groups_on(
        admission,
        root,
        cmds,
        Mode {
            reuse: preflight_reuse(),
            compare: beside.compare,
        },
        preflight_verdicts_dir().as_deref(),
        crate::check_timing::id(),
        crate::check_memory::request_job_budget().map(|base| CargoHost {
            base,
            cpus: crate::check_memory::nproc(),
            beside: beside.jobs,
            shared: beside.shared,
            guest: guest.then_some(Guest {
                roomy: &crate::check_memory::reserve_is_free,
                loans: &loans,
            }),
            borrow: &borrow,
        }),
    )
}

/// The host-wide preflight pass journal: `$HOME/.td/preflight-verdicts-v1`.
/// Outside `~/.td/build-daemon` deliberately, since that is bound read-write
/// into every build sandbox and a recipe step must not be able to write a
/// pass. None without a HOME, and then nothing is shared.
fn preflight_verdicts_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|home| !home.is_empty())
        .map(|home| Path::new(&home).join(".td/preflight-verdicts-v1"))
}

/// Whether a command may answer from the host journal: not under
/// TD_CHECK_FULL, and never in forge mode, where code the run executes
/// could have written the pass (`CHECKS.md`, "Forge mode").
fn preflight_reuse() -> bool {
    std::env::var_os("TD_CHECK_FULL").is_none() && !crate::forge_manifest::active()
}

// `ready --forge`'s steps: ready.rs reaches the builder only through this
// module (`HOST_ONLY_ENGINE_SOURCES`).
pub(crate) use crate::forge_manifest::{
    against as forge_against, refuse_flag as forge_refuse_flag, run as forge_run,
};

/// Bytes a host-wide journal file is trimmed to once it holds twice this:
/// some twenty thousand verdicts, a hundred-odd full runs, so an old
/// branch's proofs age out.
const SHARED_PREFLIGHT_BYTES: u64 = 4 << 20;

/// Recorded trees a run compares with its own, newest first: each costs a
/// `git diff`.
const SHARED_PREFLIGHT_CANDIDATES: usize = 64;

/// Of those, how many of the nearest the selection weighs.
const SHARED_PREFLIGHT_TREES: usize = 8;

const PREFLIGHT_PASS: &str = "pass";
const PREFLIGHT_FAIL: &str = "fail";

/// A journal line: `TREE\tVERDICT\tCOMMAND`.
fn preflight_line(tree: &str, verdict: &str, cmd: &str) -> String {
    format!("{tree}\t{verdict}\t{cmd}")
}

/// A git object name, SHA-1 or SHA-256, as `write-tree` prints it: what a
/// journal line may hand to git as a tree.
fn git_object_name(name: &str) -> bool {
    matches!(name.len(), 40 | 64)
        && name
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// The host-wide journal key a run's commands' wall times are kept under,
/// as `SECONDS\tCOMMAND` lines, beside the toolchain-keyed passes (whose
/// keys are digests). They order a run's starts and decide nothing, so
/// they are not keyed by toolchain or content.
const DURATIONS_KEY: &str = "durations";

/// Bytes the durations file is trimmed to once it holds twice this.
const DURATIONS_BYTES: u64 = 256 << 10;

/// Diagnostics for executed commands, separate from scheduling estimates
/// and pass records. Offsets share the workers' clock across parallel lanes.
struct Attempt {
    lane: usize,
    offset: std::time::Duration,
    elapsed: std::time::Duration,
    status: i32,
    native: crate::native_tests::NativeTimes,
}

impl Attempt {
    fn record(
        &self,
        admission: &allocation::Alloc,
        journal: &crate::verdict_journal::Journal,
        run: u128,
        cmd: &str,
    ) {
        if cmd.contains(['\t', '\n', '\r']) {
            return;
        }
        let (access, tool) = self.native.tool.unwrap_or(("-", std::time::Duration::ZERO));
        if let Ok(row) = allocation::format_in(
            admission,
            format_args!(
                "{run}\t{}\t{}\t{}\t{}\t{access}\t{}\t{}\t{cmd}",
                self.lane,
                self.offset.as_millis(),
                self.elapsed.as_millis(),
                self.status,
                tool.as_millis(),
                self.native.consumer.as_millis(),
            ),
        ) {
            journal.record_bounded("command-times", &[row], Some(1 << 20));
        }
    }
}

/// A durations line.
fn duration_line(secs: u64, cmd: &str) -> String {
    format!("{secs}\t{cmd}")
}

/// `cmd`'s newest recorded wall time in `lines`, oldest first, in seconds.
fn recorded_duration(lines: &[String], cmd: &str) -> Option<u64> {
    lines.iter().rev().find_map(|line| {
        let (secs, recorded) = line.split_once('\t')?;
        if recorded == cmd {
            secs.parse().ok()
        } else {
            None
        }
    })
}

/// The groups that run longest in a full check by key, longest first: how
/// groups without a recorded time start, as all do in a check guest, whose
/// home is new. The workspace, longest of all, goes before them. A stale
/// entry costs only time.
const LONGEST_GROUPS: &[&str] = &[
    "td-db-server",
    "td-forge",
    "td-compositor",
    "td-db",
    "td-agent",
    "td-js-web",
    "td-mta",
    "td-web",
    "td-layout",
    "td-mta-schema",
    "td-js",
    "td-protector",
    "(no-std)",
    "td-editor",
    "td-luks",
    "td-mail",
    "td-secret",
];

/// Where a group stands in `LONGEST_GROUPS`, the workspace's first and an
/// unlisted one last.
fn long_group_rank(key: Option<&str>) -> usize {
    let Some(key) = key else { return 0 };
    LONGEST_GROUPS
        .iter()
        .position(|name| *name == key)
        .map_or(usize::MAX, |at| at.saturating_add(1))
}

/// The order groups start in, as (expected seconds, group) pairs: longest
/// first, a group holding a command with no recorded time before every
/// other, ties by `long_group_rank` and then in table order. A group is
/// expected to take the sum of its commands' times.
fn start_order<K: AsRef<str>, T>(
    admission: &allocation::Alloc,
    groups: &[(Option<K>, Vec<T>)],
    took: &dyn Fn(&T) -> Option<u64>,
) -> Option<Vec<(u64, usize)>> {
    let mut order = allocation::with_capacity_in(admission, groups.len()).ok()?;
    for (i, (_, list)) in groups.iter().enumerate() {
        let total = list
            .iter()
            .try_fold(0u64, |sum, cmd| Some(sum.saturating_add(took(cmd)?)));
        allocation::push_in(admission, &mut order, (total.unwrap_or(u64::MAX), i)).ok()?;
    }
    let rank = |i: usize| {
        long_group_rank(
            groups
                .get(i)
                .and_then(|(key, _)| key.as_ref().map(K::as_ref)),
        )
    };
    order.sort_unstable_by_key(|&(total, i)| (std::cmp::Reverse(total), rank(i), i));
    Some(order)
}

/// A hosted run's lanes: (width, build jobs per lane, memory tokens a lane
/// beyond the first borrows). The request's base grant pays for the first
/// lane, so a lane takes no more jobs than that grant pays for, and the
/// lanes together no more than the CPUs the `beside` jobs of check targets
/// running alongside leave. Lanes of one job each, or in a check `guest`,
/// which has no peer, may be half as many as those CPUs, still at most
/// `MAX_CARGO_GROUPS`.
fn hosted_lanes(
    groups: usize,
    cpus: usize,
    beside: usize,
    base: u64,
    guest: bool,
) -> (usize, usize, usize) {
    use crate::check_memory::jobs_for_budget;
    let width = cargo_group_width(groups, cpus);
    let free = cpus.saturating_sub(beside).max(1);
    let most = width.max((free / 2).min(MAX_CARGO_GROUPS).min(groups));
    let width = if guest { most } else { width };
    let jobs = jobs_for_budget(base, free).min((free / width.max(1)).max(1));
    let width = if jobs == 1 { most } else { width };
    (width, jobs, jobs.saturating_mul(job_tokens()))
}

/// The memory tokens one build job costs.
fn job_tokens() -> usize {
    use crate::check_memory::{BUILD_JOB_TOKEN_BYTES, TOKEN_BYTES};
    usize::try_from(BUILD_JOB_TOKEN_BYTES / TOKEN_BYTES).unwrap_or(usize::MAX)
}

/// The most jobs a run borrows beside its lanes' own (`spare_jobs`).
const MAX_SPARE_JOBS: usize = 16;

/// Alone in a guest, the grants for jobs beyond the lanes' own: one for
/// each CPU without one, while the pool lends the memory it costs.
fn spare_jobs<T>(
    cpus: usize,
    lanes: usize,
    borrow: impl Fn() -> Option<T>,
) -> ([Option<T>; MAX_SPARE_JOBS], usize) {
    let mut grants = [const { None }; MAX_SPARE_JOBS];
    let mut jobs = 0;
    for grant in grants.iter_mut().take(cpus.saturating_sub(lanes)) {
        *grant = borrow();
        if grant.is_none() {
            break;
        }
        jobs += 1;
    }
    (grants, jobs)
}

/// Where a command that ran did so: its zero-based lane, its start from the
/// lanes' own, and what Cargo says it spent compiling.
#[derive(Clone, Copy)]
struct Ran {
    lane: usize,
    at: std::time::Duration,
    compile: Option<u64>,
}

/// `run_cargo_groups`, with whether a journaled pass may answer a command,
/// and where the host-wide journal is, given rather than read from the
/// environment; it plans as a run outside the check host does.
#[cfg(test)]
fn run_cargo_groups_with(root: &Path, cmds: &[String], reuse: bool, shared: Option<&Path>) -> i32 {
    run_cargo_groups_on(
        &allocation::Alloc::UNLIMITED,
        root,
        &tests::fixture_legs(cmds),
        reuse.into(),
        shared,
        Some(7),
        None,
    )
}

/// One Cargo command's answer for the forge manifest, with what part of
/// its time Cargo spent compiling, or the commit whose check answered it.
fn record_cargo(
    root: &Path,
    line: &str,
    answer: crate::forge_manifest::Answer,
    key: &str,
    elapsed: std::time::Duration,
    ran: Option<Ran>,
    from: Option<&str>,
) {
    let mut buf = [0; 96];
    let from = from.map(|commit| commit.get(..12).unwrap_or(commit));
    let detail = match (ran, from) {
        (Some(ran), _) => {
            let (lane, at) = (ran.lane, ran.at.as_millis());
            match ran.compile {
                Some(ms) => allocation::format_into(
                    &mut buf,
                    format_args!("compile={ms} lane={lane} at={at}"),
                ),
                None => allocation::format_into(&mut buf, format_args!("lane={lane} at={at}")),
            }
            .ok()
        }
        (None, Some(commit)) => {
            allocation::format_into(&mut buf, format_args!("from={commit}")).ok()
        }
        (None, None) => None,
    }
    .unwrap_or("-");
    crate::forge_manifest::record(
        root,
        &crate::forge_manifest::Entry {
            kind: crate::forge_manifest::Kind::Cargo,
            name: line,
            answer,
            key,
            millis: u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX),
            detail,
        },
    );
}

// The scheduling estimate covers execution alone, even on a contended lane.
fn time_preflight<T>(
    leg: &CargoLeg,
    journal: Option<&crate::verdict_journal::Journal>,
    db: &std::sync::Mutex<crate::check_timing::DbTimes>,
    report: impl Fn(std::fmt::Arguments<'_>),
    run: impl FnOnce() -> T,
) -> (T, std::time::Duration) {
    use std::time::Instant;
    let is_db = leg.db_test();
    let cmd = &leg.line;
    let mut waiting = None;
    let slot = journal.filter(|_| is_db).and_then(|journal| {
        let slot = journal.hold_db_tests(|| {
            waiting = Some(Instant::now());
            report(format_args!("waiting for another td-db-server test run"));
        });
        if let Err(e) = &slot {
            report(format_args!(
                "running td-db-server without shared lock: {e}"
            ));
        }
        slot.ok()
    });
    let waited = waiting.map(|start| start.elapsed()).unwrap_or_default();
    report(format_args!("running: {cmd}"));
    let started = Instant::now();
    let result = run();
    let elapsed = started.elapsed();
    drop(slot);
    if is_db {
        let mut times = db.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        times.wait += waited;
        times.run += elapsed;
    }
    (result, elapsed)
}

/// One lane runs on the base grant. Above the width a split of that
/// grant could support, let a peer take the memory between groups.
fn keep_cargo_lane<T>(
    grants: &mut [Option<T>],
    floor: usize,
    renew: impl FnOnce() -> Option<T>,
) -> bool {
    let Some(slot) = grants
        .iter_mut()
        .filter(|g| g.is_some())
        .nth(floor.saturating_sub(1))
    else {
        return true;
    };
    drop(slot.take());
    *slot = renew();
    slot.is_some()
}

/// Borrow the loan a guest's lane still lacks as soon as `borrow`, told how
/// many are held, lends one: false once `done`, when no group is left to
/// run on it. It asks under the grants' lock, so no two lanes count the
/// same loans.
fn join_cargo_lane<T>(
    grants: &std::sync::Mutex<[Option<T>; MAX_CARGO_GROUPS]>,
    done: impl Fn() -> bool,
    borrow: impl Fn(usize) -> Option<T>,
) -> bool {
    while !done() {
        std::thread::sleep(LOAN_POLL);
        // The last group can start meanwhile.
        if done() {
            return false;
        }
        let mut grants = grants
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let held = grants.iter().flatten().count();
        let Some(slot) = grants.iter_mut().skip(1).find(|slot| slot.is_none()) else {
            return false;
        };
        *slot = borrow(held);
        if slot.is_some() {
            return true;
        }
    }
    false
}

/// How a guest's lanes ran, for its report.
struct GuestLanes {
    /// Lanes from the start, and lanes in all.
    first: usize,
    lanes: usize,
    /// Build jobs of each, and those shared beside.
    jobs: usize,
    spare: usize,
    /// Milliseconds, summed over the lanes.
    unlent: u64,
    held_back: u64,
    lowest: Option<crate::check_memory::Lowest>,
}

fn mib(bytes: u64) -> u64 {
    bytes / (1024 * 1024)
}

/// The manifest's `cargo-lanes` phase, and what a person reads of it.
fn report_guest_lanes(root: &Path, took: std::time::Duration, ran: &GuestLanes) {
    let (low, at) = ran
        .lowest
        .map_or((0, 0), |low| (mib(low.bytes), low.at.as_millis()));
    let reserve = mib(crate::check_memory::reserve_bytes().unwrap_or(0));
    let GuestLanes {
        first,
        lanes,
        jobs,
        spare,
        unlent,
        held_back,
        ..
    } = ran;
    let mut buf = [0; 192];
    let detail = allocation::format_into(
        &mut buf,
        format_args!(
            "lanes={lanes} first={first} jobs={jobs} spare={spare} unlent={unlent} \
             held-back={held_back} low-mib={low} low-at={at} reserve-mib={reserve}"
        ),
    )
    .unwrap_or("-");
    crate::forge_manifest::phase_detail(root, "cargo-lanes", took, detail);
    println!("affected-checks: cargo lanes: {detail}");
}

/// A command running in a guest's lane, counted until it is dropped.
struct RunningStep<'a>(&'a std::sync::Mutex<usize>);

impl Drop for RunningStep<'_> {
    fn drop(&mut self) {
        let mut running = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *running = running.saturating_sub(1);
    }
}

/// Wait until a guest's next command may start: while `roomy`, or when no
/// lane runs one, as then no command's end would make room. Also how long
/// that took.
fn start_step<'a>(
    running: &'a std::sync::Mutex<usize>,
    roomy: &dyn Fn() -> bool,
) -> (RunningStep<'a>, std::time::Duration) {
    let since = std::time::Instant::now();
    loop {
        {
            let mut count = running
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if *count == 0 || roomy() {
                *count = count.saturating_add(1);
                return (RunningStep(running), since.elapsed());
            }
        }
        std::thread::sleep(LOAN_POLL);
    }
}

/// How often a lane looks for a loan or for memory it lacks, and a finished
/// one for the jobs its loan pays for.
const LOAN_POLL: std::time::Duration = std::time::Duration::from_millis(200);

/// The check targets running beside the preflights, none by default: the
/// build jobs they take, which the hosted lanes leave on the CPUs, the
/// lanes' shared jobs, which gain them when the targets finish, and whether
/// they have.
#[derive(Clone, Copy, Default)]
pub(crate) struct Beside<'a> {
    jobs: usize,
    shared: Option<&'a shared_jobs::SharedJobs>,
    /// `Mode::compare`.
    compare: bool,
    ended: Option<&'a std::sync::atomic::AtomicBool>,
}

impl Beside<'_> {
    fn running(&self) -> bool {
        self.ended
            .is_some_and(|ended| !ended.load(std::sync::atomic::Ordering::Acquire))
    }
}

/// A check guest, which serves one request: a loan kept there keeps nobody
/// waiting.
#[derive(Clone, Copy)]
struct Guest<'a> {
    /// Whether its memory reserve is free.
    roomy: &'a (dyn Fn() -> bool + Sync),
    /// The most loans of so many tokens its pool ever pays for.
    loans: &'a (dyn Fn(usize) -> usize + Sync),
}

struct CargoHost<'a> {
    base: u64,
    cpus: usize,
    beside: usize,
    shared: Option<&'a shared_jobs::SharedJobs>,
    guest: Option<Guest<'a>>,
    /// Lends that many tokens, or none, to lanes holding so many in loans.
    borrow: &'a (dyn Fn(usize, usize) -> Option<crate::check_memory::MemoryPermit> + Sync),
}

/// Whether recorded passes answer steps, and whether each crate's tests that
/// pass in their view run on the whole checkout as well, where as many must
/// pass and be ignored. What a test that finds a file missing and passes for
/// it would have found shows only there.
#[derive(Clone, Copy)]
struct Mode {
    reuse: bool,
    compare: bool,
}

impl From<bool> for Mode {
    fn from(reuse: bool) -> Self {
        Self {
            reuse,
            compare: false,
        }
    }
}

/// `run_cargo_groups_with`, and the hosted request's budget,
/// when it has one: its lanes beyond the first then borrow their own
/// memory tokens (`hosted_lanes`), returning them as lanes retire.
fn run_cargo_groups_on(
    admission: &allocation::Alloc,
    root: &Path,
    cmds: &[CargoLeg],
    mode: Mode,
    shared: Option<&Path>,
    run_id: Option<u128>,
    hosted: Option<CargoHost<'_>>,
) -> i32 {
    use crate::check_timing::{start, DbTimes, Phase};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Mutex, PoisonError};
    let setup = start(Phase::CargoSetup);
    // Held to the end of the run, in this worktree only, so a second run
    // here waits; without it nothing is reused or recorded.
    let local = root.join(".td-build-cache/preflight-verdicts");
    let held = crate::verdict_journal::Journal::new(local.clone()).hold_run();
    if held.is_some() {
        sweep_preflight_leftovers(root, &local);
    }
    let journal = shared.map(|dir| crate::verdict_journal::Journal::new(dir.to_path_buf()));
    // The content this run starts on, as a git tree any worktree of the
    // repository can diff against, and the host it runs on.
    let tree = held
        .as_ref()
        .and(journal.as_ref())
        .and_then(|_| content_tree(root));
    let host = tree.as_ref().and_then(|_| preflight_host(root));
    let digest_key = |digest: &[u8; 32]| {
        let mut d = crate::sha256::Sha256::new();
        d.update(digest);
        crate::sha256::to_base16(&d.finalize())
    };
    let key = host.as_ref().map(|h| digest_key(&h.full));
    let engine_key = host.as_ref().map(|h| digest_key(&h.engine));
    let canon = canonical_preflight();
    // One reader graph for every journaled tree weighed: the tree is taken
    // to hold still until the groups start, as each weighing already took
    // it to.
    let mut memo = ReaderGraphMemo::default();
    // The commands journaled under the engine-keyed digest: plain Cargo
    // runs of uncoupled crates, as this binary would spawn them.
    let coupled = match engine_key {
        Some(_) => builder_coupled(admission, root, &mut memo),
        None => None,
    };
    // Engine-keyed: a plain Cargo run of an uncoupled crate. A canonical
    // line naming no builder is the line that runs.
    let engine_keyed = |cmd: &CargoLeg| {
        engine_keyed_line(cmd)
            && cmd.member_name().is_some_and(|name| {
                coupled
                    .as_ref()
                    .is_some_and(|set| !set.iter().any(|c| c == name))
            })
    };
    let key_for = |cmd: &CargoLeg| match engine_keyed(cmd) {
        true => engine_key.as_deref(),
        false => key.as_deref(),
    };
    // The manifest names each command's key by these two entries.
    let key_name = |cmd: &CargoLeg| match (engine_keyed(cmd), &engine_key, &key) {
        (true, Some(_), _) => "cargo-engine",
        (false, _, Some(_)) => "cargo-binary",
        _ => "-",
    };
    for (name, value) in [("cargo-binary", &key), ("cargo-engine", &engine_key)] {
        if let Some(value) = value {
            crate::forge_manifest::record(
                root,
                &crate::forge_manifest::Entry {
                    kind: crate::forge_manifest::Kind::Key,
                    name,
                    answer: crate::forge_manifest::Answer::None,
                    key: value,
                    millis: 0,
                    detail: "-",
                },
            );
        }
    }
    // Each measured tree's paths, kept for the selection that weighs it.
    let deltas = std::cell::RefCell::new(std::collections::HashMap::new());
    let mut misses = crate::check_timing::Misses::default();
    let mut vouchers = Vouchers::default();
    match (&journal, &key, &engine_key, &tree) {
        (Some(journal), Some(key), Some(engine_key), Some(tree)) => {
            let (mut engine_wanted, mut wanted) = (Vec::new(), Vec::new());
            for cmd in cmds {
                let target = if engine_keyed(cmd) {
                    &mut engine_wanted
                } else {
                    &mut wanted
                };
                if allocation::push_in(admission, target, canon(&cmd.line)).is_err() {
                    eprintln!("affected-checks: cargo preflight storage refused");
                    return 1;
                }
            }
            // A tree's paths, measured once; the engine-keyed weighing
            // ranks by those outside `builder/`, which it sets aside.
            let measure = |from: &str, engine: bool| {
                if !deltas.borrow().contains_key(from) {
                    let changed = tree_delta(root, from, tree)?;
                    deltas.borrow_mut().insert(from.to_string(), changed);
                }
                let deltas = deltas.borrow();
                let changed = deltas.get(from)?;
                Some(
                    changed
                        .iter()
                        .filter(|p| !engine || !p.starts_with("builder/"))
                        .count(),
                )
            };
            if !wanted.is_empty() {
                vouchers.binary = shared_preflight_passes(
                    &journal.read_lines(key),
                    tree,
                    &wanted,
                    &mut misses,
                    |from| measure(from, false),
                    |from| {
                        let deltas = deltas.borrow();
                        let changed = deltas.get(from)?;
                        let mut cleared =
                            cleared_preflights(admission, Some(&mut memo), root, changed, &canon)?;
                        // Under the same builders a coupled crate can still
                        // read a changed builder file.
                        if changed.iter().any(|p| p.starts_with("builder/")) {
                            let coupled = coupled.as_ref()?;
                            for cmd in cmds {
                                if cmd
                                    .member_name()
                                    .is_some_and(|name| coupled.iter().any(|c| c == name))
                                {
                                    cleared.remove(&canon(&cmd.line));
                                }
                            }
                        }
                        Some(cleared)
                    },
                );
            }
            if !engine_wanted.is_empty() {
                vouchers.engine = shared_preflight_passes(
                    &journal.read_lines(engine_key),
                    tree,
                    &engine_wanted,
                    &mut misses,
                    |from| measure(from, true),
                    |from| {
                        let deltas = deltas.borrow();
                        let changed = deltas.get(from)?;
                        cleared_engine_keyed(admission, Some(&mut memo), root, changed, &canon)
                    },
                );
            }
        }
        _ => misses.unavailable = cmds.len(),
    }
    // What each step sees. A run that cannot tell records no pass.
    let mut views = None;
    if let (Some(journal), Some(tree), Some(coupled)) = (shared, &tree, &coupled) {
        let files = step_keys::Files::of(admission, root, tree, &mut memo, coupled, cmds);
        let made = files.and_then(|files| {
            let views = crate_view::Views::open(admission, journal, root)
                .map_err(|e| told(admission, format_args!("no place for the views: {e}")))?;
            Ok((views, files))
        });
        match made {
            Ok(made) => views = Some(made),
            Err(e) => eprintln!(
                "affected-checks: steps run in the checkout and leave no pass: {}",
                error_text(&e)
            ),
        }
    }
    let tree = tree.filter(|_| views.is_some() || !cmds.iter().any(CargoLeg::viewed));
    // A forge run answers from the passes its worker lent, and no other.
    let mut steps = Vec::new();
    let lent = td_engine::forge_passes::Passes::lent(admission, root);
    if lent.is_some() {
        vouchers = Vouchers::default();
    }
    if let (Some(lent), Some(host), Some((_, files)), Some(coupled)) =
        (&lent, &host, &views, &coupled)
    {
        let keyed = files
            .keys(admission, coupled, host, cmds, &canon)
            .and_then(|keys| {
                if std::env::var_os("TD_CHECK_FULL").is_none() {
                    vouchers.lent = step_keys::lent(admission, lent, &keys)?;
                }
                Ok(keys)
            });
        match keyed {
            Ok(keys) => steps = keys,
            Err(e) => eprintln!("affected-checks: no pass is reused: {}", error_text(&e)),
        }
    }
    let reuse = mode.reuse || !vouchers.lent.is_empty();
    // The groups run on the memory its sources held.
    drop(memo);
    if !reuse {
        misses = crate::check_timing::Misses {
            forced: cmds.len(),
            ..Default::default()
        };
    }
    // Appends verdicts for this run's tree, each under its command's key;
    // nothing without a journal.
    let mark = |cmd: &CargoLeg, lines: &[String]| {
        if let (Some(journal), Some(key)) = (&journal, key_for(cmd)) {
            for line in lines {
                journal.record_bounded(
                    key,
                    std::slice::from_ref(line),
                    Some(SHARED_PREFLIGHT_BYTES),
                );
            }
        }
    };
    let answer = |line: &str, passed: bool| {
        if let Some((_, key)) = steps.iter().find(|(step, _)| step == line) {
            if let Err(e) = td_engine::forge_passes::answer(root, key, passed) {
                eprintln!("affected-checks: the answer of {line} is not kept: {e}");
            }
        }
    };
    let reused = AtomicUsize::new(0);
    let mut groups: Vec<(Option<&str>, Vec<&CargoLeg>)> = Vec::new();
    for cmd in cmds {
        let key = cmd.group_key();
        if let Some((_, list)) = groups.iter_mut().find(|(k, _)| *k == key) {
            if allocation::push_in(admission, list, cmd).is_err() {
                eprintln!("affected-checks: cargo preflight storage refused");
                return 1;
            }
        } else {
            let mut list = Vec::new();
            if allocation::push_in(admission, &mut list, cmd).is_err()
                || allocation::push_in(admission, &mut groups, (key, list)).is_err()
            {
                eprintln!("affected-checks: cargo preflight storage refused");
                return 1;
            }
        }
    }
    if groups.is_empty() {
        return 0;
    }
    // Longest first, by what each took when it last ran here, so the run
    // does not end on a long group started late.
    // Read and kept only under the run hold, as the passes are.
    let timings = held.as_ref().and(journal.as_ref());
    let took = timings
        .map(|j| j.read_lines(DURATIONS_KEY))
        .unwrap_or_default();
    let Some(order) = start_order(admission, &groups, &|cmd| {
        let line = canon(&cmd.line);
        if reuse && vouchers.first(&line).is_some() {
            Some(0)
        } else {
            recorded_duration(&took, &line)
        }
    }) else {
        eprintln!("affected-checks: cargo scheduling storage refused");
        return 1;
    };
    let caller = std::env::var("CARGO_BUILD_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|j| *j > 0);
    // A group a journaled pass answers in full needs no lane.
    let to_run = groups
        .iter()
        .filter(|(_, list)| {
            list.iter()
                .any(|cmd| !(reuse && vouchers.first(&canon(&cmd.line)).is_some()))
        })
        .count();
    // Hosted, the base grant pays for the first lane and each further one
    // borrows its share without waiting. In a guest a lane refused it asks
    // again while groups are left. Elsewhere a base and a gate grant stay
    // free, and when the pool lends too little to beat the base grant split
    // between lanes, as every hosted run did before, that split it is.
    let mut lane_grants: [Option<crate::check_memory::MemoryPermit>; MAX_CARGO_GROUPS] =
        Default::default();
    let mut borrowed = 0;
    let mut renewal = None;
    let guest = hosted.as_ref().and_then(|host| host.guest);
    // What a guest's lane without its loan asks for.
    let mut wanted = None;
    let mut lanes = 0;
    let mut shared_jobs = None;
    let (width, jobs) = match hosted {
        Some(CargoHost {
            base,
            cpus,
            beside,
            shared,
            borrow,
            ..
        }) => {
            shared_jobs = shared;
            let (most, jobs, tokens) =
                hosted_lanes(to_run.max(1), cpus, beside, base, guest.is_some());
            let most = match guest {
                Some(guest) => most.min((guest.loans)(tokens).saturating_add(1)),
                None => most,
            };
            for grant in lane_grants.iter_mut().take(most).skip(1) {
                *grant = borrow(tokens, tokens.saturating_mul(borrowed));
                if grant.is_none() {
                    break;
                }
                borrowed += 1;
            }
            let floor = cargo_group_plan(
                to_run.max(1),
                cpus,
                Some(crate::check_memory::jobs_for_budget(
                    base,
                    cpus.saturating_sub(beside).max(1),
                )),
            );
            if guest.is_some() {
                lanes = most;
                wanted = Some((tokens, borrow));
                (borrowed + 1, jobs)
            } else if borrowed + 1 < floor.0 {
                lane_grants = Default::default();
                borrowed = 0;
                floor
            } else {
                if borrowed + 1 > floor.0 {
                    renewal = Some((floor.0, tokens, borrow));
                }
                (borrowed + 1, jobs)
            }
        }
        None => cargo_group_plan(groups.len(), crate::check_memory::nproc(), caller),
    };
    let own_jobs = match shared_jobs {
        Some(_) => None,
        None => shared_jobs::SharedJobs::new(admission).ok(),
    };
    let shared_jobs = shared_jobs.or(own_jobs.as_ref());
    // Held to the end of the run, as nothing else can want them.
    let (_spare_grants, spare) = match hosted {
        // A guest whose targets run later or not at all.
        Some(CargoHost {
            cpus,
            beside: 0,
            borrow,
            guest: Some(_),
            ..
        }) if width == lanes && shared_jobs.is_some() => {
            spare_jobs(cpus, width.saturating_mul(jobs), || borrow(job_tokens(), 0))
        }
        _ => spare_jobs(0, 0, || None),
    };
    if groups.len() > 1 {
        print!(
            "affected-checks: {} cargo groups, {width} at a time, {jobs} build job(s) each",
            groups.len()
        );
        if spare > 0 {
            print!(" and {spare} more between them");
        }
        if lanes > width {
            print!(", up to {lanes} as memory is lent");
        }
        // Beside the check targets, the first lane runs on the lent twin.
        let grant = match &hosted {
            Some(h) if h.beside > 0 => "the lent twin of the request's grant",
            _ => "the request's grant",
        };
        match (hosted, caller) {
            (Some(_), _) if borrowed > 0 => print!(
                " ({borrowed} lane(s) borrowed {} GiB each beside {grant})",
                jobs.saturating_mul(2)
            ),
            (Some(_), _) => print!(" (on {grant})"),
            (None, Some(t)) => print!(" (CARGO_BUILD_JOBS={t} for the run)"),
            (None, None) => {}
        }
        println!();
    }
    // Each running cargo has one job; the rest of a lane's are shared.
    let lane_jobs = jobs.saturating_sub(1);
    if let Some(shared) = shared_jobs {
        shared.add(width.saturating_mul(lane_jobs).saturating_add(spare));
    }
    // The lanes still taking groups.
    let running = AtomicUsize::new(width);
    // In a guest: milliseconds its lanes spent without a loan while groups
    // remained, and those they held a command back for memory; the commands
    // running; and the lanes that got to run.
    let unlent = std::sync::atomic::AtomicU64::new(0);
    let held_back = std::sync::atomic::AtomicU64::new(0);
    let busy = Mutex::new(0);
    let joined = AtomicUsize::new(width);
    // A lane's jobs leave with its loan: false while others use them.
    let withdraw = || shared_jobs.is_none_or(|shared| shared.take(lane_jobs));
    let jobs = jobs.to_string();
    let libraries = views
        .as_ref()
        .and_then(|(views, _)| crate::rustc_cache::RunCache::create(views.dir()));
    let jobs = crate::host_bin::BuildJobs {
        count: &jobs,
        makeflags: shared_jobs.map(shared_jobs::SharedJobs::makeflags),
        libraries: libraries.as_ref().map(crate::rustc_cache::RunCache::dir),
        hidden: None,
    };
    let next = AtomicUsize::new(0);
    let codes: Vec<Mutex<Option<i32>>> = groups.iter().map(|_| Mutex::new(None)).collect();
    // Serializes the REPORTING, not the work.
    let pen = Mutex::new(());
    // A lane that finds no group left returns one borrowed grant, whichever
    // it is, so the lanes still running hold what they need beyond the base.
    let lane_grants = Mutex::new(lane_grants);
    let db = Mutex::new(DbTimes::default());
    let tools = SharedTools::default();
    drop(setup);
    let workers = start(Phase::CargoWorkers);
    let epoch = std::time::Instant::now();
    let watch = guest.and_then(|_| crate::check_memory::FreeWatch::start());
    std::thread::scope(|scope| {
        for lane in 0..lanes.max(width) {
            let (next, codes, pen, groups) = (&next, &codes, &pen, &groups);
            let (withdraw, running, (unlent, held_back)) =
                (&withdraw, &running, (&unlent, &held_back));
            let (host, tree, vouchers, reused, canon, mark) =
                (&host, &tree, &vouchers, &reused, &canon, &mark);
            let (order, timings, lane_grants) = (&order, &timings, &lane_grants);
            let answer = &answer;
            let views = &views;
            let (db, journal) = (&db, journal.as_ref());
            let tools = &tools;
            let (busy, joined) = (&busy, &joined);
            scope.spawn(move || {
                let add = |total: &std::sync::atomic::AtomicU64, waited: std::time::Duration| {
                    let millis = u64::try_from(waited.as_millis()).unwrap_or(u64::MAX);
                    total.fetch_add(millis, Ordering::Relaxed);
                };
                if lane >= width {
                    let Some((tokens, borrow)) = wanted else {
                        return;
                    };
                    let since = std::time::Instant::now();
                    let lent = join_cargo_lane(
                        lane_grants,
                        || next.load(Ordering::Relaxed) >= order.len(),
                        |held| borrow(tokens, tokens.saturating_mul(held)),
                    );
                    add(unlent, since.elapsed());
                    if !lent {
                        return;
                    }
                    joined.fetch_add(1, Ordering::Relaxed);
                    running.fetch_add(1, Ordering::AcqRel);
                    if let Some(shared) = shared_jobs {
                        shared.add(lane_jobs);
                    }
                }
                while let Some(&(_, i)) = order.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let Some((_, list)) = groups.get(i) else {
                        break;
                    };
                    let mut code = 0;
                    let mut ran = false;
                    let mut passed: Vec<(&CargoLeg, String)> = Vec::new();
                    let mut view = None;
                    for &leg in list {
                        let cmd = &leg.line;
                        let line = canon(cmd);
                        if reuse {
                            if let Some(from) = vouchers.first(&line) {
                                let _held = pen.lock().unwrap_or_else(PoisonError::into_inner);
                                let lent = !vouchers.lent.is_empty();
                                let place = if lent { "in the check of" } else { "on tree" };
                                println!(
                                    "================ {cmd}: REUSED (passed {place} {from}, \
                                 which differs here in nothing it reads) ================"
                                );
                                reused.fetch_add(1, Ordering::Relaxed);
                                record_cargo(
                                    root,
                                    &line,
                                    crate::forge_manifest::Answer::Reused,
                                    key_name(leg),
                                    std::time::Duration::ZERO,
                                    None,
                                    lent.then_some(from),
                                );
                                continue;
                            }
                        }
                        ran = true;
                        // Owed here until it passes: a run that reds or is
                        // stopped leaves this content answered by no pass.
                        let failed = tree
                            .as_deref()
                            .map(|t| vec![preflight_line(t, PREFLIGHT_FAIL, &line)])
                            .unwrap_or_default();
                        mark(leg, &failed);
                        let step = guest.map(|guest| {
                            let (step, waited) = start_step(busy, guest.roomy);
                            add(held_back, waited);
                            step
                        });
                        let mut native = crate::native_tests::NativeTimes::default();
                        let made = match (views, &view) {
                            (Some(views), None) => step_view(admission, root, views, leg),
                            _ => Ok(None),
                        };
                        let refused = match made {
                            Ok(made) => {
                                view = view.or(made);
                                None
                            }
                            Err(e) => Some(e),
                        };
                        let place = view.as_ref().filter(|_| leg.viewed());
                        let place = place.map(crate_view::View::path);
                        let compared = mode.compare && leg.is_counted() && place.is_some();
                        // Counts are read from the whole output, and a refusal
                        // is all there is.
                        let live =
                            crate::host_bin::forge_live_log() && !compared && refused.is_none();
                        let ((offset, (status, output)), elapsed) = time_preflight(
                            leg,
                            journal,
                            db,
                            |message| {
                                let _held = pen.lock().unwrap_or_else(PoisonError::into_inner);
                                println!("affected-checks: {message}");
                            },
                            || {
                                let offset = epoch.elapsed();
                                if let Some(refused) = refused {
                                    return (offset, (1, refused.into_bytes()));
                                }
                                let result = run_cargo_captured(
                                    admission,
                                    root,
                                    leg,
                                    crate::host_bin::BuildJobs {
                                        hidden: place.map(|view| (root, view)),
                                        ..jobs
                                    },
                                    tools,
                                    &mut native,
                                    live,
                                );
                                if !compared || result.0 != 0 {
                                    return (offset, result);
                                }
                                let whole = run_cargo_captured(
                                    admission,
                                    root,
                                    leg,
                                    jobs,
                                    tools,
                                    &mut Default::default(),
                                    false,
                                );
                                (offset, crate_view::compare(admission, result.1, whole))
                            },
                        );
                        drop(step);
                        let got = crate::host_bin::preflight_status(cmd, status, &output);
                        record_cargo(
                            root,
                            &line,
                            match got {
                                0 => crate::forge_manifest::Answer::Pass,
                                _ => crate::forge_manifest::Answer::Fail,
                            },
                            key_name(leg),
                            elapsed,
                            Some(Ran {
                                lane,
                                at: offset,
                                compile: crate::forge_manifest::cargo_compile_millis(&output),
                            }),
                            None,
                        );
                        if got != 0 {
                            let kind = crate::forge_manifest::Kind::Cargo;
                            crate::forge_manifest::said(root, kind, &line, &output);
                        }
                        if let (Some(journal), Some(run)) = (timings, run_id) {
                            Attempt {
                                lane,
                                offset,
                                elapsed,
                                status: got,
                                native,
                            }
                            .record(admission, journal, run, &line);
                        }
                        {
                            use std::io::Write;
                            let _held = pen.lock().unwrap_or_else(PoisonError::into_inner);
                            // One stream: banners and body together under one
                            // redirect, and nothing for a CI runner that buffers
                            // the two apart to reorder.
                            let mut out = std::io::stdout().lock();
                            let _ = writeln!(
                                out,
                                "================ {cmd} ({}s) ================",
                                elapsed.as_secs()
                            );
                            if !live {
                                let _ = out.write_all(&output);
                                if !output.ends_with(b"\n") {
                                    let _ = writeln!(out);
                                }
                            }
                            if got != status {
                                let _ = writeln!(
                                    out,
                                    "cargo-test: workspace reported no passing tests"
                                );
                            }
                            let missing = place.filter(|_| got != 0).and_then(|place| {
                                let name = leg.member_name()?;
                                let hidden = views.as_ref()?.1.hidden(admission, name).ok()?;
                                crate_view::hint(admission, name, place, &output, &hidden)
                            });
                            if let Some(missing) = missing {
                                let _ = writeln!(out, "{missing}");
                            }
                            let verdict = match got {
                                0 => "PASS".to_string(),
                                code => format!("FAIL (exit {code})"),
                            };
                            let _ =
                                writeln!(out, "================ {cmd}: {verdict} ================");
                            let _ = out.flush();
                        }
                        if got != 0 {
                            answer(&line, false);
                            // Again: a pass another worktree recorded on this
                            // content while this ran does not outweigh the red.
                            // And on each tree whose pass would have answered
                            // here (a forced run's, or a run on a host change
                            // the key misses): those passes are in doubt too,
                            // and a later edit here could reach them again.
                            let vouching = vouchers.get(&line).map(Vec::as_slice);
                            mark(
                                leg,
                                &red_lines(tree.as_deref(), vouching.unwrap_or_default(), &line),
                            );
                            if code == 0 {
                                code = got;
                            }
                            // One library's probe says nothing of the next.
                            if leg.action == CargoAction::NoStd {
                                continue;
                            }
                            break;
                        }
                        if let Some(journal) = timings {
                            let took = duration_line(elapsed.as_secs(), &line);
                            journal.record_bounded(DURATIONS_KEY, &[took], Some(DURATIONS_BYTES));
                        }
                        // Only if the content is still what the run started on:
                        // a pass over an edit made meanwhile proves neither.
                        if let Some(t) = tree {
                            if content_tree(root).as_ref() == Some(t)
                                && allocation::push_in(
                                    admission,
                                    &mut passed,
                                    (leg, preflight_line(t, PREFLIGHT_PASS, &line)),
                                )
                                .is_err()
                            {
                                eprintln!(
                                    "affected-checks: cargo preflight result storage refused"
                                );
                                code = 1;
                                break;
                            }
                        }
                    }
                    // The host once per group rather than per command: its
                    // probes are the expensive part of the recheck.
                    let stable = !passed.is_empty()
                        && host.as_ref().is_some_and(|initial| {
                            preflight_host(root).is_some_and(|now| {
                                now.full == initial.full && now.engine == initial.engine
                            })
                        });
                    if stable {
                        for (leg, record) in &passed {
                            mark(leg, std::slice::from_ref(record));
                            answer(&canon(&leg.line), true);
                        }
                    }
                    if let Some(cell) = codes.get(i) {
                        *cell.lock().unwrap_or_else(PoisonError::into_inner) = Some(code);
                    }
                    let Some((floor, tokens, borrow)) = renewal else {
                        continue;
                    };
                    if !ran {
                        continue;
                    }
                    if next.load(Ordering::Relaxed) >= order.len() {
                        break;
                    }
                    let mut grants = lane_grants.lock().unwrap_or_else(PoisonError::into_inner);
                    // At the floor no loan is renewed, and no job moves.
                    if grants.iter().flatten().count() < floor || !withdraw() {
                        continue;
                    }
                    let kept = keep_cargo_lane(&mut *grants, floor, || borrow(tokens, 0));
                    drop(grants);
                    if !kept {
                        // Our loan is already back in the pool.
                        {
                            let _held = pen.lock().unwrap_or_else(PoisonError::into_inner);
                            println!(
                                "affected-checks: returned a borrowed cargo lane \
                                 between groups ({tokens} GiB)"
                            );
                        }
                        running.fetch_sub(1, Ordering::AcqRel);
                        return;
                    }
                    if let Some(shared) = shared_jobs {
                        shared.add(lane_jobs);
                    }
                }
                running.fetch_sub(1, Ordering::AcqRel);
                // Without loans the run's own grant pays for this lane's one
                // job to its end, and in a guest a loan nobody else can want
                // does, so the others take it.
                if borrowed == 0 || guest.is_some() {
                    if let Some(shared) = shared_jobs {
                        shared.add(1);
                    }
                }
                if guest.is_some() {
                    return;
                }
                // Return one loan as soon as a sibling's build lets go of the
                // jobs it pays for; the last lane's end returns them all.
                while running.load(Ordering::Acquire) > 0 {
                    let mut grants = lane_grants.lock().unwrap_or_else(PoisonError::into_inner);
                    if grants.iter().all(Option::is_none) {
                        break;
                    }
                    if withdraw() {
                        drop(grants.iter_mut().find_map(Option::take));
                        break;
                    }
                    drop(grants);
                    std::thread::sleep(LOAN_POLL);
                }
            });
        }
    });
    if guest.is_some() {
        report_guest_lanes(
            root,
            epoch.elapsed(),
            &GuestLanes {
                first: width,
                lanes: joined.into_inner(),
                jobs: lane_jobs.saturating_add(1),
                spare,
                unlent: unlent.into_inner(),
                held_back: held_back.into_inner(),
                lowest: watch.and_then(|w| w.finish()),
            },
        );
    }
    drop(workers);
    let reused = reused.load(Ordering::Relaxed);
    let db = db.into_inner().unwrap_or_else(PoisonError::into_inner);
    crate::check_timing::cargo(cmds.len(), reused, key.as_deref(), misses, db);
    if reused > 0 {
        println!(
            "affected-checks: {reused} of {} cargo command(s) reused from passes on this host \
             over the same inputs (TD_CHECK_FULL=1 runs them again)",
            cmds.len()
        );
    }
    for cell in &codes {
        // A group nothing reported is a group that did not run to its end,
        // which is a failure, not a pass.
        match cell.lock().unwrap_or_else(PoisonError::into_inner).take() {
            Some(0) => {}
            Some(code) => return code,
            None => return 1,
        }
    }
    0
}

/// What its crate's steps see of the checkout, for `leg` if it runs so.
fn step_view(
    admission: &allocation::Alloc,
    root: &Path,
    (views, files): &(crate_view::Views, step_keys::Files),
    leg: &CargoLeg,
) -> Result<Option<crate_view::View>, String> {
    let Some(name) = leg.member_name().filter(|_| leg.viewed()) else {
        return Ok(None);
    };
    let Some(paths) = files.view(name) else {
        return Ok(None);
    };
    let made = views.view(admission, root, name, paths);
    made.map(Some)
        .map_err(|e| told(admission, format_args!("the view of {name}: {e}")))
}

/// A refusal's text, empty where there is no room for it.
fn told(admission: &allocation::Alloc, text: std::fmt::Arguments<'_>) -> String {
    allocation::format_in(admission, text).unwrap_or_default()
}

/// What a red of `line` on `tree` records: `fail` there, and on every tree
/// whose pass vouched for it there. Nothing without a tree.
fn red_lines(tree: Option<&str>, vouching: &[String], line: &str) -> Vec<String> {
    let Some(tree) = tree else {
        return Vec::new();
    };
    std::iter::once(tree)
        .chain(vouching.iter().map(String::as_str))
        .map(|from| preflight_line(from, PREFLIGHT_FAIL, line))
        .collect()
}

/// Under the worktree's run hold: the private indexes a killed run left
/// beside the real one (`content_tree`), and the per-worktree journal's
/// retired key files, which the host-wide journal replaced.
fn sweep_preflight_leftovers(root: &Path, local: &Path) {
    if let Some(dir) = git_index_path(root).as_deref().and_then(Path::parent) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                if entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with(PREFLIGHT_INDEX)
                {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(local) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) {
                let _ = std::fs::remove_file(entry.path());
            }
        }
    }
}

/// A preflight command as the shared journal spells it: this binary's quoted
/// path, which the format and crate-driver commands start with and which
/// names the worktree, becomes `td-builder`. Which td-builder it was is in
/// the host key (`preflight_host`).
fn canonical_preflight() -> impl Fn(&str) -> String {
    let me = std::env::current_exe()
        .ok()
        .and_then(|exe| shell_quote(&exe));
    move |cmd: &str| match &me {
        Some(me) => cmd.replace(me.as_str(), "td-builder"),
        None => cmd.to_string(),
    }
}

/// The prefix of `content_tree`'s private index files.
const PREFLIGHT_INDEX: &str = "td-preflight-index-";

/// `git` in the worktree at `root`, with the caller's repository variables
/// cleared and an `index` of its own if given; stdout when it succeeds.
fn preflight_git(root: &Path, args: &[&str], index: Option<&Path>) -> Option<Vec<u8>> {
    let mut cmd = Command::new("git");
    cmd.args(args)
        .current_dir(root)
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    crate::host_bin::arm_check_child(&mut cmd);
    let out = cmd.output().ok()?;
    out.status.success().then_some(out.stdout)
}

/// The worktree's own index file, which a linked worktree keeps in its
/// private git directory.
fn git_index_path(root: &Path) -> Option<PathBuf> {
    let real = preflight_git(
        root,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        None,
    )?;
    Some(PathBuf::from(String::from_utf8(real).ok()?.trim_end()))
}

/// The worktree's content as a git tree: its index with every tracked and
/// untracked, unignored file as it is now added over it, written through a
/// private copy beside the real index so neither it nor HEAD moves. Every
/// worktree of the repository shares the objects, so another can diff
/// against it. None where git cannot say, and then nothing is shared.
fn content_tree(root: &Path) -> Option<String> {
    static INDEXES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let real = git_index_path(root)?;
    let index = real.parent()?.join(format!(
        "{PREFLIGHT_INDEX}{}-{}",
        std::process::id(),
        INDEXES.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    ));
    // A copy keeps the real index's stat cache, so only changed files are
    // hashed; without one the add hashes the whole tree.
    let _ = std::fs::copy(&real, &index);
    let tree = preflight_git(root, &["add", "--all", "--", "."], Some(&index))
        .and_then(|_| preflight_git(root, &["write-tree"], Some(&index)));
    let _ = std::fs::remove_file(&index);
    let _ = std::fs::remove_file(index.with_extension("lock"));
    let tree = String::from_utf8(tree?).ok()?;
    let tree = tree.trim_end();
    git_object_name(tree).then(|| tree.to_string())
}

/// The paths that differ between trees `from` and `to`, renames as their
/// two halves. None when git cannot compare them, either is not an object
/// name, or a path that is no document has no mapping.
fn tree_delta(root: &Path, from: &str, to: &str) -> Option<Vec<String>> {
    if !git_object_name(from) || !git_object_name(to) {
        return None;
    }
    let out = preflight_git(
        root,
        &["diff", "--name-only", "--no-renames", "-z", from, to, "--"],
        None,
    )?;
    let changed = out
        .split(|b| *b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| String::from_utf8(p.to_vec()).ok())
        .collect::<Option<Vec<String>>>()?;
    let roster = discover_gate_crates(root);
    // Tests can read a document. Keep it in the delta, for its crate or for
    // the crates that name it. Other ignored paths still block reuse.
    let comparable = changed
        .iter()
        .all(|path| path.ends_with(".md") || mapped_path(root, &roster, path));
    (!changed.is_empty() && comparable).then_some(changed)
}

/// Given the complete list validated by `tree_delta`, clear only known
/// commands outside its selection; with no path, every known command. A
/// selection error clears nothing.
fn cleared_preflights(
    admission: &allocation::Alloc,
    memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    changed: &[String],
    canon: &impl Fn(&str) -> String,
) -> Option<std::collections::HashSet<String>> {
    let known = cargo_test_cmds_all(admission, root).ok()?;
    let roster = discover_gate_crates(root).ok()?;
    let owed: Option<std::collections::HashSet<String>> = match changed.is_empty() {
        true => None,
        false => Some(
            narrow_cargo_commands(admission, memo, root, &roster, changed)
                .ok()?
                .iter()
                .map(|c| canon(&c.line))
                .collect(),
        ),
    };
    Some(
        known
            .iter()
            .map(|c| canon(&c.line))
            .filter(|c| owed.as_ref().is_none_or(|owed| !owed.contains(c)))
            .collect(),
    )
}

/// For each of `wanted`, the recorded trees whose pass of it vouches for
/// `tree`, nearest first. `lines` are `preflight_line`s, oldest first; a
/// tree's newest line for a command is its verdict there, and a line that
/// is not one, or whose tree is not an object name, is skipped. A command
/// whose verdict on `tree` is `fail` has no voucher at all: it last ran on
/// this content and did not pass, so no pass anywhere answers for it.
/// Otherwise a pass on `tree` vouches; of the other trees with a wanted
/// pass, the newest `SHARED_PREFLIGHT_CANDIDATES` are measured by
/// `distance` (None: they cannot vouch), and the nearest
/// `SHARED_PREFLIGHT_TREES` vouch for the commands `cleared` names.
fn shared_preflight_passes(
    lines: &[String],
    tree: &str,
    wanted: &[String],
    misses: &mut crate::check_timing::Misses,
    mut distance: impl FnMut(&str) -> Option<usize>,
    mut cleared: impl FnMut(&str) -> Option<std::collections::HashSet<String>>,
) -> std::collections::HashMap<String, Vec<String>> {
    use std::collections::{HashMap, HashSet};
    let wanted_set: HashSet<&str> = wanted.iter().map(String::as_str).collect();
    let mut verdicts: HashMap<(&str, &str), bool> = HashMap::new();
    // Trees with a standing pass, newest first, and what passed on each.
    let mut trees: Vec<&str> = Vec::new();
    let mut passes: HashMap<&str, Vec<&str>> = HashMap::new();
    for line in lines.iter().rev() {
        let mut fields = line.splitn(3, '\t');
        let (Some(from), Some(verdict), Some(cmd)) = (fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let pass = match verdict {
            PREFLIGHT_PASS => true,
            PREFLIGHT_FAIL => false,
            _ => continue,
        };
        if !wanted_set.contains(cmd)
            || !git_object_name(from)
            || verdicts.contains_key(&(from, cmd))
        {
            continue;
        }
        verdicts.insert((from, cmd), pass);
        if pass {
            let on = passes.entry(from).or_default();
            if on.is_empty() {
                trees.push(from);
            }
            on.push(cmd);
        }
    }
    let mut vouchers: HashMap<String, Vec<String>> = HashMap::new();
    let mut vouch = |from: &str, cmd: &str| {
        if verdicts.get(&(tree, cmd)) != Some(&false) {
            vouchers
                .entry(cmd.to_string())
                .or_default()
                .push(from.to_string());
        }
    };
    for cmd in passes.get(tree).into_iter().flatten() {
        vouch(tree, cmd);
    }
    let mut near: Vec<(usize, &str)> = trees
        .iter()
        .filter(|from| **from != tree)
        .take(SHARED_PREFLIGHT_CANDIDATES)
        .filter_map(|from| Some((distance(from)?, *from)))
        .collect();
    // Stable: among equals, the newer first.
    near.sort_by_key(|(d, _)| *d);
    let mut compared = [None; SHARED_PREFLIGHT_TREES];
    for ((_, from), slot) in near.into_iter().zip(&mut compared) {
        let Some(carried) = cleared(from) else {
            continue;
        };
        *slot = Some(from);
        for cmd in passes.get(from).into_iter().flatten() {
            if carried.contains(*cmd) {
                vouch(from, cmd);
            }
        }
    }
    // Classify only after deciding reuse. A fail marker also covers an
    // interrupted run, and an unreadable journal looks empty.
    for cmd in wanted.iter().map(String::as_str) {
        if vouchers.contains_key(cmd) {
            continue;
        }
        if lines.is_empty() {
            misses.empty += 1;
        } else if verdicts.get(&(tree, cmd)) == Some(&false) {
            misses.blocked += 1;
        } else if compared
            .iter()
            .flatten()
            .any(|from| verdicts.get(&(*from, cmd)) == Some(&true))
        {
            misses.affected += 1;
        } else if trees
            .iter()
            .any(|from| verdicts.get(&(*from, cmd)) == Some(&true))
        {
            misses.not_compared += 1;
        } else {
            misses.no_pass += 1;
        }
    }
    vouchers
}

/// The digest of what an executable runs: an ELF64's header and program
/// headers, and the bytes of its loadable segments, but none of its symbol
/// table. Two worktrees' builds of the same td-builder differ only there,
/// in local symbol names LLVM derives from the absolute `#[path]` of the
/// gate registry, so a whole-file digest would share nothing between them.
/// Anything not such an ELF, or one these headers do not describe, is
/// hashed whole. None when the file cannot be read.
fn loaded_digest(path: &Path) -> Option<Vec<u8>> {
    let file = std::fs::File::open(path).ok()?;
    let metadata = file.metadata().ok()?;
    // Only a regular file's length is its content's: a directory or a
    // procfs file would hash as empty.
    if !metadata.is_file() {
        return None;
    }
    let len = metadata.len();
    // Streamed through one buffer: a debug td-builder is over 100 MiB, and
    // every test of the crate that keys a preflight shares one data limit.
    let mut buffer = [0u8; 64 * 1024];
    if let Some(digest) = elf_loaded_digest(&file, len, &mut buffer) {
        return Some(digest);
    }
    let mut h = crate::sha256::Sha256::new();
    h.update(b"file");
    hash_file_range(&mut h, &file, &mut buffer, 0, len)?;
    Some(h.finalize().to_vec())
}

/// Hashes `start..end` of `file`, which must lie within it.
fn hash_file_range(
    h: &mut crate::sha256::Sha256,
    file: &std::fs::File,
    buffer: &mut [u8],
    mut start: u64,
    end: u64,
) -> Option<()> {
    use std::os::unix::fs::FileExt;
    while start < end {
        let n = usize::try_from(end - start).map_or(buffer.len(), |n| n.min(buffer.len()));
        if n == 0 {
            return None;
        }
        let chunk = buffer.get_mut(..n)?;
        file.read_exact_at(chunk, start).ok()?;
        h.update(chunk);
        start += n as u64;
    }
    Some(())
}

fn elf_loaded_digest(file: &std::fs::File, len: u64, buffer: &mut [u8]) -> Option<Vec<u8>> {
    use std::os::unix::fs::FileExt;
    // Little-endian fields of `N` bytes read from a slice, so every offset
    // below is a small constant into a bounds-checked slice.
    fn read<const N: usize>(slice: &[u8], at: usize) -> Option<u64> {
        let field: [u8; N] = slice.get(at..at.checked_add(N)?)?.try_into().ok()?;
        let mut wide = [0u8; 8];
        wide.get_mut(..N)?.copy_from_slice(&field);
        Some(u64::from_le_bytes(wide))
    }
    const HEADER: u64 = 0x40;
    let mut header = [0u8; HEADER as usize];
    if len < HEADER {
        return None;
    }
    file.read_exact_at(&mut header, 0).ok()?;
    // ELF, 64-bit, little-endian.
    if header.get(..6) != Some(b"\x7fELF\x02\x01") {
        return None;
    }
    // The section-table fields (e_shoff, e_shentsize, e_shnum, e_shstrndx)
    // are not read by the loader, and e_shoff moves with the symbol names:
    // hashed as zeros, from the header copy laid over the file wherever a
    // hashed range covers it.
    header.get_mut(0x28..0x30)?.fill(0);
    header.get_mut(0x3a..)?.fill(0);
    let phoff = read::<8>(&header, 0x20)?;
    let entsize = read::<2>(&header, 0x36)?;
    let count = read::<2>(&header, 0x38)?;
    if entsize < 56 || phoff < HEADER {
        return None;
    }
    let table_end = phoff.checked_add(entsize.checked_mul(count)?)?;
    if table_end > len {
        return None;
    }
    let mut h = crate::sha256::Sha256::new();
    h.update(b"elf-load");
    h.update(&header);
    hash_file_range(&mut h, file, buffer, phoff, table_end)?;
    let mut entry = [0u8; 56];
    for n in 0..count {
        file.read_exact_at(&mut entry, phoff + n * entsize).ok()?;
        // PT_LOAD: what the loader maps.
        if read::<4>(&entry, 0)? != 1 {
            continue;
        }
        let start = read::<8>(&entry, 8)?;
        let end = start.checked_add(read::<8>(&entry, 32)?)?;
        if end > len {
            return None;
        }
        if start < HEADER {
            let (from, to) = (
                usize::try_from(start).ok()?,
                usize::try_from(end.min(HEADER)).ok()?,
            );
            h.update(header.get(from..to)?);
        }
        if end > HEADER {
            hash_file_range(&mut h, file, buffer, start.max(HEADER), end)?;
        }
    }
    Some(h.finalize().to_vec())
}

/// td-photo runs its decode oracles when dav1d is present on PATH.
const PREFLIGHT_PATH_TOOLS: &[&str] = &["dav1d"];

/// The trees whose passes vouch for each command here, from the journal
/// under each key; a command is wanted under one key only.
#[derive(Default)]
struct Vouchers {
    binary: std::collections::HashMap<String, Vec<String>>,
    engine: std::collections::HashMap<String, Vec<String>>,
    /// Per command, the commit whose check passed it, as the forge worker
    /// says; then the other two are empty.
    lent: Vec<(String, String)>,
}

impl Vouchers {
    fn get(&self, line: &str) -> Option<&Vec<String>> {
        self.binary.get(line).or_else(|| self.engine.get(line))
    }

    /// The tree or commit whose pass answers the command.
    fn first(&self, line: &str) -> Option<&str> {
        let lent = self.lent.iter().find(|(l, _)| l == line);
        lent.map(|(_, commit)| commit)
            .or_else(|| self.get(line).and_then(|v| v.first()))
            .map(String::as_str)
    }
}

/// The digest of the host-only code that judges, records and keys a
/// preflight verdict (`tests::PREFLIGHT_RECORDER`), which
/// `the_preflight_recorder_digest_is_pinned` holds to its sources. The
/// engine-keyed digest takes it, so a change to that code re-keys every
/// engine-keyed pass as an engine change does.
pub(crate) const PREFLIGHT_RECORDER_DIGEST: &str =
    "104d459894a06ecd3bcd15587af667ae6ace8c775e3eff432da0500d5ec0563f";

/// The host digests a preflight verdict is held under: `full`
/// binds both builders' loaded bytes, `engine` only their engine
/// fingerprints (`engine_keyed`), and `step` only the code that builds, runs
/// and judges a step (`step_keys`).
struct PreflightHost {
    full: [u8; 32],
    engine: [u8; 32],
    step: [u8; 32],
}

/// The engine fingerprint the runner at `path` was built with, as it
/// reports it, or None if it cannot say.
fn reported_engine_fingerprint(path: &Path) -> Option<[u8; 64]> {
    let mut cmd = Command::new(path);
    cmd.arg("engine-fingerprint")
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    crate::host_bin::arm_check_child(&mut cmd);
    let out = cmd.output().ok()?;
    let text = out.stdout.strip_suffix(b"\n")?;
    (out.status.success()
        && text.len() == 64
        && text
            .iter()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(b)))
    .then(|| <[u8; 64]>::try_from(text).ok())
    .flatten()
}

/// Whether a canonical preflight line is a plain Cargo test or Clippy run
/// of one roster crate: nothing of td-builder's but the cargo runner and
/// the engine-side executor (`host_bin::run_preflight_line`) takes part
/// in it. The crate must also not be builder-coupled (`builder_coupled`).
fn engine_keyed_line(cmd: &CargoLeg) -> bool {
    let line = &cmd.line;
    let Some(name) = cmd.member_name().filter(|name| name.starts_with("td-")) else {
        return false;
    };
    let prefix = match cmd.action {
        CargoAction::Test { .. } | CargoAction::ExtraTest { .. } => {
            "cargo test --frozen --manifest-path "
        }
        CargoAction::Clippy => "cargo clippy --frozen --manifest-path ",
        _ => return false,
    };
    !cmd.crypto()
        && line
            .strip_prefix(prefix)
            .and_then(|path| path.strip_prefix(name))
            .and_then(|path| path.strip_prefix("/Cargo.toml"))
            .is_some_and(|args| args.is_empty() || args.starts_with(' '))
        && !line
            .as_bytes()
            .windows(b"builder".len())
            .any(|w| w.eq_ignore_ascii_case(b"builder"))
}

/// The roster crates whose tests or build may run a td-builder or read the
/// builder's files: one whose sources, with every file they include
/// outside another roster crate's sources, name the binary, its variables
/// or a path into `builder/` (`may_couple_builder`), or whose manifest
/// does in either quoting; any whose scan is incomplete; and every crate
/// that reads one of those, by the reader graph or by naming its
/// directory in that expanded text. Their legs stay binary-keyed. None
/// when the roster or its reader graph cannot be read.
fn builder_coupled(
    admission: &allocation::Alloc,
    root: &Path,
    memo: &mut ReaderGraphMemo,
) -> Option<Vec<String>> {
    let roster = discover_gate_crates(root).ok()?;
    let mut coupled: Vec<String> = Vec::new();
    // (read, reader) edges the expanded text adds to the reader graph.
    let mut named: Vec<(String, String)> = Vec::new();
    for krate in &roster {
        let scope = source_reads::Scope::Workspace(&roster, &krate.name);
        let (text, manifest, complete) = crate_reader_scope_inputs(root, krate, scope).ok()?;
        let manifest_couples = manifest.lines().map(manifest_line).any(|line| {
            may_couple_builder("", line) || line.contains("builder'") || line.contains("'builder")
        });
        if !complete || manifest_couples || may_couple_builder(&krate.name, &text) {
            push_unique(&mut coupled, &krate.name);
        }
        let mut refused = false;
        each_crate_dir_named(&text, &roster, |read| {
            if read.name != krate.name
                && !named
                    .iter()
                    .any(|(r, by)| *r == read.name && *by == krate.name)
            {
                let edge = allocation::string_in(admission, &read.name)
                    .and_then(|r| Ok((r, allocation::string_in(admission, &krate.name)?)));
                refused |= edge
                    .and_then(|edge| allocation::push_in(admission, &mut named, edge))
                    .is_err();
            }
        });
        if refused {
            return None;
        }
    }
    let graph = memo.graph(root, &roster).ok()?;
    let mut next = 0;
    while let Some(name) = coupled.get(next).cloned() {
        next += 1;
        for (read, readers) in &graph.readers {
            if *read == name {
                for reader in readers {
                    push_unique(&mut coupled, reader);
                }
            }
        }
        for (read, reader) in &named {
            if *read == name {
                push_unique(&mut coupled, reader);
            }
        }
    }
    Some(coupled)
}

/// Whether source `text` may run td-builder or read a file under
/// `builder/`: its binary or variable names, a path into or ending at the
/// builder's directory, joined in a `concat!` or split across literals or
/// not, or a bare `"builder"` a path could be joined from, but the pinned
/// literals that name no path: the workload builder's join socket every
/// crate including the engine's account table sees, a launcher word and a
/// refused selection in its test.
fn may_couple_builder(reader: &str, text: &str) -> bool {
    const NAMES: &[&str] = &[
        "td-builder",
        "td_builder",
        "TD_BUILDER",
        "builder/",
        "builder\\",
        "/builder\"",
    ];
    // The join socket's path holds a name but names no binary or file: the
    // whole path, ended by a quote or whitespace.
    const SOCKET: &str = "/run/td-builder-join";
    let in_socket = |name: &str, at: usize| {
        SOCKET.match_indices(name).any(|(offset, _)| {
            at.checked_sub(offset)
                .and_then(|start| text.get(start..))
                .and_then(|rest| rest.strip_prefix(SOCKET))
                .is_some_and(|after| {
                    after
                        .chars()
                        .next()
                        .is_none_or(|c| c == '"' || c.is_whitespace())
                })
        })
    };
    if NAMES
        .iter()
        .any(|name| text.match_indices(name).any(|(at, _)| !in_socket(name, at)))
        || source_reads::split_directory(text, "builder")
    {
        return true;
    }
    let bare = text.matches("\"builder\"").count();
    bare != 0
        && !match reader {
            "td-compositor" => {
                bare == 1 && text.contains(r#"("builder", "SETTINGS", LaunchRequest::Settings),"#)
            }
            "td-authd" => {
                bare == 1
                    && text.contains(
                        "\"review \",\n        \"builder\",\n        \"/bin/td-settings\",",
                    )
            }
            _ => false,
        }
}

/// The commands a journaled pass of an engine-keyed command on tree
/// `from` answers for here, given the paths `changed` between the trees.
/// A path under `builder/` reaches such a command only through the code
/// both binaries run, which its key holds, and the crate reads none of
/// those files, being uncoupled: so those paths are set aside, and the
/// rest narrow as usual; with none left every known command is cleared.
fn cleared_engine_keyed(
    admission: &allocation::Alloc,
    memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    changed: &[String],
    canon: &impl Fn(&str) -> String,
) -> Option<std::collections::HashSet<String>> {
    let rest: Vec<String> = changed
        .iter()
        .filter(|p| !p.starts_with("builder/"))
        .cloned()
        .collect();
    cleared_preflights(admission, memo, root, &rest, canon)
}

/// What selects and configures the toolchain a cargo preflight runs, which
/// the tree does not pin: the variables cargo and rustc read for it, every
/// cargo config cargo merges (the repository's own is in the tree; one
/// above it, as a worktree under the main checkout has, or in CARGO_HOME
/// is not), the test runner the repository's config names, and the
/// versions of the compiler cargo would pick, cargo, clippy, rustfmt, and
/// what the crypto legs build with, and the `PREFLIGHT_PATH_TOOLS` found on
/// PATH, if any. None when a required tool cannot be asked, and then
/// nothing is reused or recorded.
fn preflight_host(root: &Path) -> Option<PreflightHost> {
    // Every variable cargo or rustc may read config from (`CARGO_*`,
    // including the per-target runner and linker, and `RUST*`), but the
    // ones that set only parallelism or output, which `ready` varies per
    // run; and td's own toolchain and memory-cap variables.
    // Nor what `cargo run` sets for the td-builder it starts, which names
    // the worktree (CARGO_MANIFEST_DIR) and configures nothing.
    let volatile = |name: &str| {
        matches!(
            name,
            "CARGO_BUILD_JOBS"
                | "CARGO_MAKEFLAGS"
                | "CARGO"
                | "CARGO_MANIFEST_DIR"
                | "CARGO_MANIFEST_PATH"
                | "CARGO_MANIFEST_LINKS"
                | "CARGO_CRATE_NAME"
                | "CARGO_BIN_NAME"
                | "CARGO_PRIMARY_PACKAGE"
                | "CARGO_RUSTC_CURRENT_DIR"
        ) || name.starts_with("CARGO_TERM_")
            || name.starts_with("CARGO_PKG_")
            || name.starts_with("CARGO_BIN_EXE_")
    };
    let mut vars: Vec<(String, std::ffi::OsString)> = std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v)))
        .filter(|(k, _)| {
            (k.starts_with("CARGO_") || k.starts_with("RUST")) && !volatile(k)
                || matches!(
                    k.as_str(),
                    "TD_CC_HOME" | "TD_RUN_CAPPED_MIB" | "TD_RUST_HOME"
                )
        })
        .collect();
    vars.sort();
    let mut h = crate::sha256::Sha256::new();
    let mut engine = crate::sha256::Sha256::new();
    engine.update(b"td-preflight-engine-keyed-v1\0");
    let mut step = crate::sha256::Sha256::new();
    let feed = |h: &mut crate::sha256::Sha256, name: &str, value: Option<&[u8]>| {
        h.update(name.as_bytes());
        match value {
            Some(v) => {
                h.update(b"=");
                h.update(&(v.len() as u64).to_le_bytes());
                h.update(v);
            }
            None => h.update(b"\0absent"),
        }
    };
    // The binary-keyed digest takes both builders' loaded bytes; the
    // engine-keyed one takes their engine fingerprints instead, and the
    // step's the judges' sources and a runner that is another program.
    let mut field = |name: &str, value: Option<&[u8]>| match name {
        "runner" | "td-builder" => feed(&mut h, name, value),
        "runner engine" | "runner bytes" | "td-builder engine" | "recorder" => {
            feed(&mut engine, name, value);
            if name == "recorder" {
                feed(&mut step, name, value);
            }
        }
        "judges" | "other runner" => feed(&mut step, name, value),
        _ => {
            feed(&mut h, name, value);
            feed(&mut engine, name, value);
            feed(&mut step, name, value);
        }
    };
    field("vars", Some(&(vars.len() as u64).to_le_bytes()));
    for (name, value) in &vars {
        field(name, Some(value.as_encoded_bytes()));
    }
    let cargo_home = std::env::var_os("CARGO_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".cargo")));
    // The repository's own config is in the tree. Only configs that exist
    // enter, by where they are and what they say, so two worktrees with none
    // above them agree although their ancestors differ.
    let configs = root
        .ancestors()
        .skip(1)
        .map(|dir| dir.join(".cargo"))
        .chain(cargo_home);
    for dir in configs {
        for name in ["config.toml", "config"] {
            let path = dir.join(name);
            if let Ok(bytes) = std::fs::read(&path) {
                field(&path.display().to_string(), Some(&bytes));
            }
        }
    }
    let runner_path = root.join("target/release/td-builder");
    let runner = loaded_digest(&runner_path);
    field("runner", runner.as_deref());
    // This td-builder runs the format check and the crate drivers.
    let me = std::env::current_exe()
        .ok()
        .and_then(|exe| loaded_digest(&exe));
    field("td-builder", me.as_deref());
    let own = env!("TD_BUILDER_ENGINE_FINGERPRINT").as_bytes();
    field("td-builder engine", Some(own));
    field("recorder", Some(PREFLIGHT_RECORDER_DIGEST.as_bytes()));
    let judges = env!("TD_BUILDER_JUDGE_FINGERPRINT").as_bytes();
    field("judges", Some(judges));
    if runner != me {
        field("other runner", runner.as_deref());
    }
    // Equal loaded bytes carry the same compiled-in fingerprint. A runner
    // that cannot say is keyed by its bytes, under another name.
    let asked;
    let reported: Option<&[u8]> = match (&runner, &me) {
        (Some(r), Some(m)) if r == m => Some(own),
        (Some(_), _) => {
            asked = reported_engine_fingerprint(&runner_path);
            asked.as_ref().map(|f| f.as_slice())
        }
        _ => None,
    };
    match reported {
        Some(fingerprint) => field("runner engine", Some(fingerprint)),
        None => field("runner bytes", runner.as_deref()),
    }
    let rustc = std::env::var("RUSTC").unwrap_or_else(|_| "rustc".to_string());
    let probe = |program: &str, args: &[&str]| -> Option<Vec<u8>> {
        let out = Command::new(program)
            .args(args)
            .current_dir(root)
            .output()
            .ok()?;
        out.status.success().then_some(out.stdout)
    };
    // PATH's rustc as well as $RUSTC's: the crypto legs provision theirs
    // from PATH whatever RUSTC says.
    for (program, args) in [
        (rustc.as_str(), &["-vV"][..]),
        ("rustc", &["-vV"][..]),
        ("cargo", &["-V"][..]),
        ("cargo", &["clippy", "-V"][..]),
        ("rustfmt", &["--version"][..]),
    ] {
        let out = probe(program, args)?;
        field(&format!("{program} {}", args.join(" ")), Some(&out));
    }
    // Optional: a host without them runs no crypto leg that passes.
    let cc = probe("cc", &["--version"]);
    field("cc --version", cc.as_deref());
    // Which install of each, and what it reports, or that there is none:
    // a pass without one is not reused once one appears.
    let path = std::env::var("PATH").unwrap_or_default();
    for tool in PREFLIGHT_PATH_TOOLS {
        let found = crate::stage0::find_in_path(&path, tool).map(|bin| {
            let version = probe(&bin.to_string_lossy(), &["--version"]).unwrap_or_default();
            let bin = bin.canonicalize().unwrap_or(bin);
            let mut seen = bin.into_os_string().into_encoded_bytes();
            seen.push(b'\n');
            seen.extend(version);
            seen
        });
        field(&format!("PATH {tool}"), found.as_deref());
    }
    if let Some(home) = std::env::var_os("TD_RUST_HOME") {
        let rustc = Path::new(&home).join("bin/rustc");
        let out = probe(&rustc.to_string_lossy(), &["-vV"]);
        field("TD_RUST_HOME rustc -vV", out.as_deref());
    }
    Some(PreflightHost {
        full: h.finalize(),
        engine: engine.finalize(),
        step: step.finalize(),
    })
}

/// The most cargo groups a run has at once.
const MAX_CARGO_GROUPS: usize = 4;

/// How many cargo groups run at once: a quarter of the CPUs, at least one
/// and at most `MAX_CARGO_GROUPS`, never more than there are groups, so
/// none for none. Four concurrent builds is where a sixteen-thread host is
/// kept busy without four rustc trees competing for its memory.
fn cargo_group_width(groups: usize, cpus: usize) -> usize {
    (cpus / 4).clamp(1, MAX_CARGO_GROUPS).min(groups)
}

/// The run's width and each cargo's build jobs. A caller's `CARGO_BUILD_JOBS`
/// is the WHOLE run's: `affected-checks --run` reaches here through the
/// per-user host, which sets that variable from the request's memory budget,
/// and four cargos each taking the budget would be four budgets. So the width
/// never exceeds the count, and the cargos split it, one job each at the
/// least. A run without one takes the CPUs the same way. Nothing for no
/// groups.
fn cargo_group_plan(groups: usize, cpus: usize, caller_jobs: Option<usize>) -> (usize, usize) {
    let width = cargo_group_width(groups, cpus);
    if width == 0 {
        return (0, 0);
    }
    let total = caller_jobs.filter(|j| *j > 0).unwrap_or(cpus).max(1);
    let width = width.min(total);
    (width, (total / width).max(1))
}

/// What a run's commands build once between them.
#[derive(Default)]
struct SharedTools {
    compositor: crate::native_tests::Compositor,
    no_std: no_std::Shared,
}

// Dispatch the canonical native command here so no caller can supply a
// prebuilt tool through the environment or the public command line.
fn run_cargo_captured(
    admission: &allocation::Alloc,
    root: &Path,
    leg: &CargoLeg,
    jobs: crate::host_bin::BuildJobs<'_>,
    shared: &SharedTools,
    times: &mut crate::native_tests::NativeTimes,
    live: bool,
) -> (i32, Vec<u8>) {
    if leg.action == CargoAction::NoStd {
        use std::io::Write;
        let Some(name) = leg.member_name() else {
            eprintln!("affected-checks: no-std leg requires a crate");
            return (1, Vec::new());
        };
        let mut output = Vec::new();
        let result = no_std::preflight(admission, root, name, &shared.no_std, jobs, &mut output);
        if let Err(error) = &result {
            let reason = error_text(error);
            let _ = writeln!(output, "td-builder no-std: {reason}");
        }
        if live {
            let _ = std::io::stdout().write_all(&output);
        }
        return (i32::from(result.is_err()), output);
    }
    if leg.action != CargoAction::Native {
        return crate::host_bin::run_preflight_line(admission, root, &leg.line, jobs, live);
    }
    let Some(name) = leg.member_name() else {
        eprintln!("affected-checks: native leg requires a crate");
        return (1, Vec::new());
    };
    let Ok(manifest) = allocation::format_in(admission, format_args!("{name}/Cargo.toml")) else {
        eprintln!("affected-checks: cargo preflight storage refused");
        return (1, Vec::new());
    };
    let mut output = Vec::new();
    match native_compositor(
        admission,
        root,
        jobs.hidden.map(|(_, view)| view),
        &manifest,
        &shared.compositor,
        Some(crate::native_tests::Preflight {
            jobs,
            output: &mut output,
            times,
            live,
        }),
    ) {
        Ok(()) => (0, output),
        Err(error) => {
            let reason = error_text(&error);
            let partial = !output.is_empty() && !output.ends_with(b"\n");
            let lacks = error.is_empty()
                || (partial && allocation::push_in(admission, &mut output, b'\n').is_err())
                || allocation::extend_from_slice_in(admission, &mut output, reason.as_bytes())
                    .is_err();
            // What is streamed is not printed again from `output`.
            if lacks || live {
                eprintln!("affected-checks: {manifest}: {reason}");
            }
            (1, output)
        }
    }
}

/// Single-quote a path for the sh `-c` string preflights run through. Refuses a
/// path holding a single quote rather than guessing at an escape — the caller then
/// runs without the variable instead of running a mis-quoted command.
fn shell_quote(p: &Path) -> Option<String> {
    let s = p.to_str()?;
    if s.contains('\'') {
        return None;
    }
    Some(format!("'{s}'"))
}

/// What a guarded lock must list. The workspace root carries one `[[package]]`
/// per member. A standalone `td-*` crate carries exactly its own package plus
/// the roster crates its manifest depends on by path, transitively: never a
/// registry or git crate except the named Crypto policy. No path points
/// outside the roster, so the engine
/// workspace's members still reach a target crate only as shared source.
/// Names here are roster DIRECTORY names, for `own` and `allowed` alike. A
/// lock spells package names, so every roster crate's package name must equal
/// its directory; one that differed would red loudly on either side.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum LockMembers {
    Count(usize),
    Roster {
        own: String,
        allowed: Vec<String>,
    },
    Crypto {
        own: String,
        engine: crate::crypto_policy::Engine,
    },
}

/// The shared lock guard. Count/Roster require the exact local package set
/// and no registry source; Crypto requires what the tree's engine does.
pub(crate) fn assert_dependency_free(
    root: &Path,
    lock: &str,
    members: &LockMembers,
) -> Result<(), String> {
    // An unreadable lock is a failure, not a pass: a guard that answers OK when
    // it cannot see the file is a guard that has silently stopped guarding.
    let text = std::fs::read_to_string(root.join(lock))
        .map_err(|e| format!("{lock} could not be read: {e}"))?;
    dependency_free(lock, &text, members)
}

/// The check itself, over the lock's TEXT — no filesystem, so its cases are
/// literals in the test rather than a fixture tree.
fn dependency_free(lock: &str, text: &str, expected: &LockMembers) -> Result<(), String> {
    if let LockMembers::Crypto { own, engine } = expected {
        return crate::crypto_policy::lock_pin(*engine, own, text);
    }
    let names = lock_package_names(lock, text)?;
    match expected {
        LockMembers::Crypto { .. } => return Err("crypto lock was not dispatched".into()),
        LockMembers::Count(expected) => {
            let found = names.len();
            if found != *expected {
                return Err(format!(
                    "{lock} lists {found} packages, expected exactly {expected} (its own path \
                     members) — it must carry ZERO external crates (AGENTS.md 'Rust code'); \
                     adding one is a reviewed decision"
                ));
            }
        }
        LockMembers::Roster { own, allowed } => {
            if !names.contains(own) {
                return Err(format!("{lock} does not list its own package `{own}`"));
            }
            for name in &names {
                if name != own && !allowed.contains(name) {
                    return Err(format!(
                        "{lock} lists package `{name}`, which is neither `{own}` nor a `td-*` \
                         roster crate its manifest depends on by path — it must carry ZERO \
                         external crates (AGENTS.md 'Rust code'); a dependency outside the \
                         roster is a reviewed decision"
                    ));
                }
            }
            for dep in allowed {
                if !names.contains(dep) {
                    return Err(format!(
                        "{lock} does not list `{dep}`, which its manifest depends on by \
                         path — the committed lock is stale"
                    ));
                }
            }
        }
    }
    Ok(())
}

/// The `name` of every `[[package]]` in a lock's text, in order, refusing any
/// `source` line on the way. Headers are read as cargo reads them
/// (`normalize_header`) and values as TOML strings (`toml_string`), so a
/// spelling cargo accepts but never writes cannot read as silence. A
/// dependency-free lock has nothing but `[[package]]` tables — `[metadata]`
/// carries registry checksums and `[[patch.unused]]` a patch — so any other
/// table is refused. A package without a name, a second name in one block, or
/// a name listed twice is malformed rather than absent: a guard that reads
/// nothing out of a lock it cannot parse has stopped guarding.
pub(crate) fn lock_package_names(lock: &str, text: &str) -> Result<Vec<String>, String> {
    let mut names: Vec<String> = Vec::new();
    let mut open = false;
    let mut named = false;
    for raw in text.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with('[') {
            if open && !named {
                return Err(format!("{lock} has a [[package]] entry with no name"));
            }
            match normalize_header(line) {
                Some((header, true)) if header == "package" => {
                    open = true;
                    named = false;
                }
                Some((header, _)) => {
                    return Err(format!(
                        "{lock} carries a `[{header}]` table — a dependency-free lock lists \
                         only [[package]] entries (AGENTS.md 'Rust code')"
                    ));
                }
                None => return Err(format!("{lock}: `{line}` is not a table header")),
            }
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        // A quoted key is the same key to TOML: `"source"` reds like `source`.
        // An escaped one spells a key the eye does not see (`"source"`
        // is `source`); cargo writes none, so it is refused unread.
        let key = key.trim();
        if key.contains('\\') {
            return Err(format!(
                "{lock}: `{line}` spells a key with an escape — a lock's keys are bare"
            ));
        }
        let key = key.trim_matches(['"', '\'']);
        if key == "source" {
            return Err(format!(
                "{lock} carries an external `source = ` — it must carry ZERO external crates \
                 (AGENTS.md 'Rust code'); adding one is a reviewed decision"
            ));
        }
        if !open || key != "name" {
            continue;
        }
        if named {
            return Err(format!("{lock} has a [[package]] entry with two names"));
        }
        let Some(name) = toml_string(value) else {
            return Err(format!("{lock}: `{line}` is not a quoted package name"));
        };
        if names.iter().any(|seen| seen == name) {
            return Err(format!("{lock} lists package `{name}` twice"));
        }
        names.push(name.to_string());
        named = true;
    }
    if open && !named {
        return Err(format!("{lock} has a [[package]] entry with no name"));
    }
    if names.is_empty() {
        return Err(format!("{lock} lists no packages"));
    }
    Ok(names)
}

/// A TOML basic or literal string as the value of a `key = value` line, with
/// a trailing comment dropped: `"td-ui"`, `'td-ui'`, `"td-ui" # note`. An
/// escape inside the quotes, or anything else after them, is not a string
/// this guard reads; it refuses rather than guesses.
fn toml_string(value: &str) -> Option<&str> {
    let value = value.trim();
    let quote = value.chars().next().filter(|c| matches!(c, '"' | '\''))?;
    let inner = value.get(1..)?;
    let end = inner.find(quote)?;
    let rest = inner.get(end.checked_add(1)?..)?.trim();
    if !rest.is_empty() && !rest.starts_with('#') {
        return None;
    }
    inner
        .get(..end)
        .filter(|name| !name.is_empty() && !name.contains('\\'))
}

/// A standalone target crate the `cargo-test` preflight gates, discovered from
/// the tree rather than listed here.
///
/// Discovered, not tabled: a central table carrying a hardcoded array length
/// is the shape concurrent agents collide on, since every pair of agents
/// adding a crate would conflict on the row AND on the count. A crate joins the gate by EXISTING —
/// a `td-*/Cargo.toml` at the repo root — so adding one touches no file outside the new crate's own
/// directory.
///
/// The prefix is the whole of the discovery rule because it already describes
/// exactly the gated set: the three workspace members are compiled by
/// `--workspace`, `net` is the external-dependency tier whose lock is
/// deliberately NOT dependency-free, and none of them wears it. A crate that
/// wants the gate and cannot wear the prefix is an amendment here, which is the
/// same reviewed act that adding a row used to be.
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
struct GateCrate {
    trusted_test_root: Option<&'static str>,
    native_compositor_tests: bool,
    native_fixture_feature: Option<String>,
    /// The directory name, which is also the crate name and the manifest path
    /// the commands are spelled with: `td-sh`.
    name: String,
    /// Sibling roster crates the manifest depends on by path under
    /// `[dependencies]`, in declaration order, each admitted only in the one
    /// spelling `manifest_path_dependencies` accepts. The lock cannot say
    /// where a path dependency came from, so this is where "no path outside
    /// the roster" is established.
    path_dependencies: Vec<String>,
    /// The same under `[dev-dependencies]`. Kept apart because cargo resolves
    /// a crate's own dev-dependencies into its lock but never a dependency's,
    /// so a closure that followed them would expect packages cargo refuses
    /// to write.
    path_dev_dependencies: Vec<String>,
    /// Whether clippy lints test and bench targets too. DECLARED rather than
    /// assumed in either direction: turning it on repo-wide is more lint
    /// coverage and a separate reviewed change, and defaulting it on would red
    /// crates never clean under it on a diff that did not touch the target that
    /// is unclean.
    clippy_all_targets: bool,
    /// Extra arguments after `cargo test`'s `--` separator. Declared for the
    /// same reason: `--include-ignored` runs a DIFFERENT suite rather than more
    /// of the same one, and inheriting it repo-wide would run every crate's
    /// deliberately-ignored tests.
    test_args: Option<String>,
    /// Additional cargo test suffix, including any libtest separator.
    /// Coalesce identical commands, keep distinct suites in the same group.
    gate_test_args: Option<String>,
}

/// The `td-*` directories under `root` carrying a `Cargo.toml`, alphabetically
/// so a rendered command list never depends on readdir order.
///
/// An unreadable root, an unreadable manifest, and a malformed declaration are
/// ERRORS rather than skips. This list decides which crates are compiled at
/// all, so a discovery that quietly returns fewer of them is the dispatcher
/// narrowing its own coverage — the exact failure `HOST_ONLY_ENGINE_SOURCES`
/// refuses to allow for `affected.rs` itself. An empty answer is refused for
/// the same reason: a preflight looping over nothing exits 0 having compiled
/// nothing.
fn discover_gate_crates(root: &Path) -> Result<Vec<GateCrate>, String> {
    let entries = std::fs::read_dir(root)
        .map_err(|e| format!("{} could not be read: {e}", root.display()))?;
    let mut names: Vec<String> = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|e| format!("{} could not be walked: {e}", root.display()))?;
        let raw = entry.file_name();
        // Candidacy is decided on the lossy form: whether a name that is not
        // UTF-8 matters is answered below, once we know it is a crate at all.
        if !raw.to_string_lossy().starts_with("td-") {
            continue;
        }
        let path = entry.path();
        // Only a DIRECTORY holding a manifest is a gate member, and both
        // questions come BEFORE any judgement of the name. `read_dir` yields
        // plain files too, so asking about the name first makes a stray
        // `td-notes.txt` — or a `td-sh.orig` backup with no manifest in it —
        // red every check on the branch. `symlink_metadata` rather than
        // `is_dir()`, so "not a directory" and "could not tell" stay different
        // answers, and a linked directory is refused rather than followed: a
        // roster name is what a sibling `path = "../NAME"` dependency
        // resolves to, so a `td-*` link into another tree would put that
        // tree on the roster under a name the lock guard admits. A link to a
        // plain file is as stray as the file, and a dangling one is nothing;
        // a target that cannot be told apart is refused, as the entry itself
        // would be.
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.file_type().is_symlink() => match std::fs::metadata(&path) {
                Ok(target) if target.is_dir() => {
                    return Err(format!(
                        "{}: a symlink cannot be a roster crate — a sibling dependency \
                         must resolve to a real directory in this tree",
                        path.display()
                    ));
                }
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => {
                    return Err(format!(
                        "{}: the symlink's target could not be inspected: {e}",
                        path.display()
                    ));
                }
            },
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} could not be inspected: {e}", path.display())),
        }
        // `is_file()` answers false for a permission error or a symlink loop as
        // readily as for a missing file, which would drop a real crate from the
        // roster without a word.
        let manifest = path.join("Cargo.toml");
        match std::fs::metadata(&manifest) {
            Ok(meta) if meta.is_file() => {}
            // A `td-*` directory that is not a crate is not a gate member.
            Ok(_) => continue,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => {
                return Err(format!(
                    "{} could not be inspected: {e}",
                    manifest.display()
                ))
            }
        }
        // It IS a crate. Only now must its name be one a command can spell: the
        // name is interpolated into the same `sh -c` string as the declared
        // args, and into a `--manifest-path`. A crate-shaped directory under an
        // unusable name is refused rather than gated, because the alternative is
        // running cargo against a backup copy of a crate.
        let Some(name) = raw.to_str() else {
            return Err(format!(
                "{}: a crate directory whose name is not UTF-8 cannot be gated",
                path.display()
            ));
        };
        let bad = name
            .chars()
            .find(|c| !c.is_ascii_alphanumeric() && *c != '-' && *c != '_');
        if let Some(bad) = bad {
            return Err(format!(
                "{name}: a gated crate directory may not contain `{bad}` — rename \
                 it or move it out of the repo root"
            ));
        }
        names.push(name.to_string());
    }
    names.sort();
    let mut out: Vec<GateCrate> = Vec::new();
    for name in names {
        let manifest = root.join(&name).join("Cargo.toml");
        let text = std::fs::read_to_string(&manifest)
            .map_err(|e| format!("{} could not be read: {e}", manifest.display()))?;
        out.push(parse_gate_crate(&name, &text)?);
    }
    if out.is_empty() {
        return Err(format!(
            "no `td-*/Cargo.toml` under {} — the gate roster must not be empty",
            root.display()
        ));
    }
    Ok(out)
}

/// The roster crates a manifest depends on by path, in the one admitted
/// spelling: `NAME = { path = "../NAME" }` on its own line under
/// `[dependencies]` or `[dev-dependencies]`. Anything else in a dependency
/// table is an error rather than an unrelated line: a version, a git or
/// registry source, a feature list, a rename, a path that is not the sibling
/// directory of the same name, a `[build-dependencies]` or
/// `[workspace.dependencies]` table, or the multi-line `[dependencies.NAME]`
/// form. The manifest's shape is held narrow enough for a line reader to be
/// exact: headers are bare, so a quoted or escaped spelling cannot name the
/// admitted table another way; values stay on one line, so no multi-line
/// string can carry header-looking text; and `[target.…]`, `[patch]` and
/// `[replace]` tables, which place or redirect dependencies under keys this
/// reader never enters, are refused wherever they appear. The lock cannot
/// show where a path dependency came from — an outside copy under a roster
/// name resolves to the same `[[package]]` line — so the manifest is where
/// "no path outside the roster" is established, and the lock guard then
/// holds the lock to what the manifests declare. Whether the name is on the
/// roster is the caller's check; this reads one manifest.
fn manifest_path_dependencies(
    name: &str,
    manifest: &str,
) -> Result<(Vec<String>, Vec<String>), String> {
    if crate::crypto_policy::admitted(name) {
        crate::crypto_policy::manifest_pin(name, manifest)?;
    }
    let mut deps: Vec<String> = Vec::new();
    let mut dev: Vec<String> = Vec::new();
    let mut inside: Option<bool> = None;
    let mut seen_header = false;
    for raw in manifest.lines() {
        // A line reader cannot see through a multi-line string, inside which
        // a `[dependencies]` line is text rather than a table. Refuse the
        // form rather than guess; every roster manifest keeps values on one
        // line.
        if raw.contains("\"\"\"") || raw.contains("'''") {
            return Err(format!(
                "{name}: multi-line string `{}` — a roster manifest keeps every value on \
                 one line so its tables can be read line by line",
                raw.trim()
            ));
        }
        // A header is a bare dotted path. `normalize_header` folds quoted
        // segments for the gate table's near-miss check, so `[" dependencies "]`
        // — a different table to TOML — would read as the admitted one, and an
        // escape spells the admitted table unrecognisably: `["dependencies"]`
        // IS `[dependencies]`. The raw line is tested up to its first `]`,
        // before the comment strip below, since a `#` inside a quoted segment
        // would otherwise hide the rest of the header; a quoted segment opens
        // before any `]` it contains, and a comment after the header may say
        // what it likes. No roster manifest quotes a header.
        if let Some(rest) = raw.trim_start().strip_prefix('[') {
            let head = rest.split(']').next().unwrap_or(rest);
            if head.contains(['"', '\'', '\\']) {
                return Err(format!(
                    "{name}: header `{}` is quoted — a roster manifest's table headers \
                     are bare, so each can be read for what it is (AGENTS.md 'Rust code')",
                    raw.trim()
                ));
            }
        }
        let line = raw.split('#').next().unwrap_or(raw).trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            // A continued array element such as `[1, 2],` lands here too; the
            // gate-table reader over the same text refuses it as well.
            let Some((header, array)) = normalize_header(line) else {
                return Err(format!("{name}: `{line}` is not a section header"));
            };
            seen_header = true;
            inside = match header.as_str() {
                "dependencies" if !array => Some(false),
                "dev-dependencies" if !array => Some(true),
                _ => None,
            };
            if inside.is_none() && header.contains("dependencies") {
                return Err(format!(
                    "{name}: `{line}` is not an admitted dependency table — a roster \
                     crate depends on a sibling only as `NAME = {{ path = \"../NAME\" }}` \
                     under a bare [dependencies] or [dev-dependencies] header \
                     (AGENTS.md 'Rust code')"
                ));
            }
            // A `[target.…]` table exists to hold dependencies under a key of
            // its own (`dependencies = { … }` beneath it is that target's
            // dependency table), and `[patch]` and `[replace]` to redirect
            // what a name resolves to. None has a place in a roster manifest.
            let table = header.split('.').next().unwrap_or(&header);
            if matches!(table, "target" | "patch" | "replace") {
                return Err(format!(
                    "{name}: `{line}` places or redirects dependencies outside the \
                     admitted tables — a roster manifest carries no target, patch or \
                     replace table (AGENTS.md 'Rust code')"
                ));
            }
            continue;
        }
        if !seen_header {
            // A key before the first table is top level: `dependencies = { … }`
            // or `dependencies.NAME = { … }` there IS the dependency table in a
            // spelling this reader would otherwise never enter. Every roster
            // manifest opens with [package], so nothing legitimate is here.
            return Err(format!(
                "{name}: top-level key `{line}` precedes the first table — a roster \
                 manifest opens with [package] and declares dependencies only under \
                 a bare [dependencies] or [dev-dependencies] header"
            ));
        }
        let Some(is_dev) = inside else {
            // No other table may carry a dependency key of its own: under
            // `[workspace]`, `dependencies = { … }` is a table this reader
            // never enters. The target tables that would make one live are
            // refused above; this holds the remaining ones to the same line.
            // A continued value has no `=` and is passed over, and the key is
            // matched whole, so a `no-dependencies` feature is not one.
            if let Some((key, _)) = line.split_once('=') {
                let key = key.trim().trim_matches(['"', '\'']);
                let base = key
                    .split('.')
                    .next()
                    .unwrap_or(key)
                    .trim()
                    .trim_matches(['"', '\'']);
                if matches!(
                    base,
                    "dependencies" | "dev-dependencies" | "build-dependencies"
                ) {
                    return Err(format!(
                        "{name}: `{line}` names a dependency table outside the admitted \
                         headers — a roster crate declares dependencies only under a \
                         bare [dependencies] or [dev-dependencies] header (AGENTS.md \
                         'Rust code')"
                    ));
                }
            }
            continue;
        };
        if !is_dev
            && ((name == "td-crypto" && crate::crypto_policy::DEPENDENCIES.contains(&line))
                || (name == "td-tls-provider"
                    && crate::crypto_policy::TLS_PROVIDER_DEPENDENCIES.contains(&line)))
        {
            continue;
        }
        let admitted = line
            .split_once(" = ")
            .filter(|(key, _)| !key.is_empty() && key.chars().all(is_name_char))
            .filter(|(key, value)| *value == format!("{{ path = \"../{key}\" }}"))
            .map(|(key, _)| key);
        let Some(dep) = admitted else {
            return Err(format!(
                "{name}: dependency line `{line}` is not `NAME = {{ path = \"../NAME\" }}` — \
                 a roster crate may depend only on a sibling roster crate, by that exact \
                 spelling; anything else is a reviewed decision (AGENTS.md 'Rust code')"
            ));
        };
        if dep == name {
            return Err(format!("{name}: depends on itself"));
        }
        if deps.iter().chain(dev.iter()).any(|seen| seen == dep) {
            return Err(format!("{name}: names dependency `{dep}` twice"));
        }
        if is_dev { &mut dev } else { &mut deps }.push(dep.to_string());
    }
    Ok((deps, dev))
}

/// The crates td-fido/DESIGN.md ("Consumers") lets depend on td-fido.
const FIDO_DEPENDENTS: &[&str] = &[
    "td-web",
    "td-secret",
    "td-tpm",
    "td-protector",
    "td-boot",
    "td-install",
    "td-luks",
];

/// Refuses a direct td-fido dependency from any other roster crate: a new
/// dependent is an amendment to td-fido/DESIGN.md and this list.
fn refuse_fido_dependent(krate: &str, dep: &str) -> Result<(), String> {
    if dep == "td-fido" && !FIDO_DEPENDENTS.contains(&krate) {
        return Err(format!(
            "{krate}/Cargo.toml depends on td-fido, which only {} may \
             (td-fido/DESIGN.md, \"Consumers\")",
            FIDO_DEPENDENTS.join(", ")
        ));
    }
    Ok(())
}

/// A cargo config may not redirect a dependency behind the manifests' backs:
/// a `paths` override substitutes a directory for a dependency by name, and
/// `[patch]` or `[source]` tables replace what a name resolves to, all
/// without touching a manifest or writing a `source` line into a lock. The
/// repository config carries the test runner and nothing else, so any of
/// those keys is refused, not interpreted, under either file name cargo
/// reads and however the header is spelled. Cargo also walks up from the
/// working directory, so a roster crate may carry no `.cargo` directory of
/// its own: the repository's is the only one.
fn refuse_cargo_config_overrides(root: &Path, roster: &[GateCrate]) -> Result<(), String> {
    if roster
        .iter()
        .any(|k| crate::crypto_policy::admitted(&k.name))
    {
        crate::crypto_policy::cargo_config(root)?;
        for name in crate::crypto_policy::LOCAL_SOURCES {
            crate::crypto_policy::no_build_script(root, name)?;
        }
    }
    for krate in roster {
        let local = root.join(&krate.name).join(".cargo");
        match std::fs::symlink_metadata(&local) {
            Ok(_) => {
                return Err(format!(
                    "{}: a roster crate carries no .cargo directory — the repository's \
                     config is the only cargo config (AGENTS.md 'Rust code')",
                    local.display()
                ));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{} could not be inspected: {e}", local.display())),
        }
    }
    for name in [".cargo/config.toml", ".cargo/config"] {
        let config = root.join(name);
        let text = match std::fs::read_to_string(&config) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("{} could not be read: {e}", config.display())),
        };
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if line.contains("\"\"\"") || line.contains("'''") {
                return Err(format!(
                    "{name}: multi-line string `{line}` — the cargo config keeps every \
                     value on one line so it can be read line by line"
                ));
            }
            // The first dotted segment of a header or key names the table:
            // `[ patch.crates-io ]`, `["patch".crates-io]`, `[[patch.unused]]`,
            // `[paths]`, `paths = […]` and `patch.crates-io.NAME = …` all
            // read as what they are. Comments are not stripped first, since
            // a `#` inside a quoted segment would hide the rest of a header.
            // A line that is neither — a value continued from an array's
            // opening line — is passed over: the key that opened it was read.
            let head = if line.starts_with('[') {
                line.trim_start_matches('[')
            } else if let Some((key, _)) = line.split_once('=') {
                key
            } else {
                continue;
            };
            let segment = head.split(['.', ']']).next().unwrap_or(head).trim();
            // An escape spells a table name the eye does not see:
            // `"paths"` is `paths`. No key here needs one.
            if head.contains('\\')
                || (segment.trim_matches(['"', '\'']) == "env" && line.contains('\\'))
            {
                return Err(format!(
                    "{name} spells a key with an escape (`{line}`) — the cargo \
                     config's keys are bare, so each can be read for what it is \
                     (AGENTS.md 'Rust code')"
                ));
            }
            // `include` loads further config files this guard would never
            // read; it is refused with the redirects.
            let table = segment.trim_matches(['"', '\'']).trim();
            if matches!(table, "paths" | "patch" | "source" | "include") {
                return Err(format!(
                    "{name} redirects dependency resolution (`{line}`) — the roster's \
                     manifests are the only place a dependency may point, and this \
                     file the only cargo config (AGENTS.md 'Rust code')"
                ));
            }
        }
    }
    Ok(())
}

/// Every roster crate `name`'s lock lists beyond itself, sorted: its own
/// dependencies and dev-dependencies, then transitively the dependencies —
/// never the dev-dependencies — of what those reach, which is what cargo
/// resolves. Cargo cannot resolve a cycle, and a name already collected is
/// not revisited here.
fn roster_closure(roster: &[GateCrate], name: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut pending: Vec<String> = roster
        .iter()
        .find(|krate| krate.name == name)
        .map(|krate| {
            krate
                .path_dependencies
                .iter()
                .chain(krate.path_dev_dependencies.iter())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    while let Some(next) = pending.pop() {
        if next == name || out.contains(&next) {
            continue;
        }
        if let Some(krate) = roster.iter().find(|krate| krate.name == next) {
            pending.extend(krate.path_dependencies.iter().cloned());
        }
        out.push(next);
    }
    out.sort();
    out
}

/// The table a crate declares its gating in, normalized (no brackets).
const GATE_SECTION: &str = "package.metadata.td-gate";

/// A section header line reduced to the table it names: no trailing comment, no
/// brackets, no per-segment quoting, no incidental whitespace.
///
/// `[ package.metadata."td-gate" ] # note` and `[package.metadata.td-gate]` are
/// the same table to cargo, so they must be the same table here — otherwise the
/// spellings cargo accepts are exactly the ones that read as silence.
fn normalize_header(line: &str) -> Option<(String, bool)> {
    let head = line.split('#').next().unwrap_or(line).trim();
    let inner = head.strip_prefix('[')?.strip_suffix(']')?;
    // `[[x]]` is an array of tables, not the table. Unwrapping the second pair
    // lets the NEAR-MISS check below see it; `array` keeps it from being read
    // as a declaration.
    let (inner, array) = match inner.strip_prefix('[').and_then(|i| i.strip_suffix(']')) {
        Some(i) => (i, true),
        None => (inner, false),
    };
    let mut out = String::new();
    for seg in inner.split('.') {
        if !out.is_empty() {
            out.push('.');
        }
        out.push_str(seg.trim().trim_matches(['"', '\'']).trim());
    }
    Some((out, array))
}

/// Whether a normalized header is a NEAR MISS for the gate table: the same
/// block, misspelled. Case and `_`/`-` are folded because those are the typos a
/// manifest author actually makes.
fn resembles_gate_section(header: &str) -> bool {
    let relaxed = header.replace('_', "-").to_ascii_lowercase();
    if relaxed == GATE_SECTION {
        return true;
    }
    match relaxed.strip_prefix("package.metadata.") {
        Some(rest) => rest.starts_with("td"),
        None => false,
    }
}

/// Roster crates that exist only to test others: they assert and panic as a
/// test does, so a crate may name one under `[dev-dependencies]` and never
/// under `[dependencies]`, where it would link into a shipped binary.
const TEST_SUPPORT_CRATES: &[&str] = &["td-test-compositor"];

/// The optional `[package.metadata.td-gate]` block, over the manifest TEXT so
/// its cases are literals in the test rather than a fixture tree.
///
/// Cargo ignores `package.metadata`, which makes it the crate's own place to
/// say how it wants to be gated without a central table hearing about it.
/// Absent means the defaults, which is what most crates want and what makes
/// adding one a zero-central-edit act. An UNKNOWN key is an error rather than a
/// shrug: a mistyped `clippy-all-targets` that parsed as nothing would silently
/// drop lint coverage, which is the failure this whole roster exists to stop.
fn parse_gate_crate(name: &str, manifest: &str) -> Result<GateCrate, String> {
    let (path_dependencies, path_dev_dependencies) = manifest_path_dependencies(name, manifest)?;
    if let Some(support) = path_dependencies
        .iter()
        .find(|dependency| TEST_SUPPORT_CRATES.contains(&dependency.as_str()))
    {
        return Err(format!(
            "{name}: {support} is test support; name it under [dev-dependencies] only"
        ));
    }
    let mut out = GateCrate {
        trusted_test_root: None,
        native_compositor_tests: false,
        native_fixture_feature: None,
        name: name.to_string(),
        path_dependencies,
        path_dev_dependencies,
        clippy_all_targets: false,
        test_args: None,
        gate_test_args: None,
    };
    let mut inside = false;
    let mut in_metadata_root = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            let Some((header, array)) = normalize_header(line) else {
                return Err(format!("{name}: `{line}` is not a section header"));
            };
            inside = !array && header == GATE_SECTION;
            in_metadata_root = !array && header == "package.metadata";
            // A NEAR MISS is an error rather than an unrelated table. The
            // per-key strictness below buys nothing if the block that NAMES
            // those keys can be misspelled into silence: `td_gate`, `td-gat`
            // and `TD-GATE` would each take every default and say nothing,
            // which is the exact failure the unknown-key refusal exists to
            // prevent. Anything else under `package.metadata.td*` is refused
            // too — a future unrelated `td-` table there is a reviewed rename,
            // which is cheaper than a silent default.
            if !inside && resembles_gate_section(&header) {
                // `[[package.metadata.td-gate]]` reaches here too: an array of
                // tables is not the table, and reading it as one would be a
                // guess about what its author meant.
                return Err(format!(
                    "{name}: `[{header}]` is not `[{GATE_SECTION}]` — fix the \
                     name or remove it, rather than leaving a block that \
                     declares nothing"
                ));
            }
            continue;
        }
        // Cargo also accepts the dotted (`td-gate.clippy-all-targets = …`) and
        // inline-table (`td-gate = { … }`) spellings of the same table. This
        // parser reads neither, so it REFUSES them rather than taking the
        // defaults and saying nothing.
        if in_metadata_root {
            if let Some((key, _)) = line.split_once('=') {
                // Folded the way the header is, and with every quote removed
                // rather than trimmed: `"td-gate".clippy-all-targets` leaves a
                // quote in the middle that a trim would keep.
                let key: String = key
                    .chars()
                    .filter(|c| *c != '"' && *c != '\'' && !c.is_whitespace())
                    .collect::<String>()
                    .replace('_', "-")
                    .to_ascii_lowercase();
                if key == "td-gate" || key.starts_with("td-gate.") {
                    return Err(format!(
                        "{name}: spell the gate block as `[{GATE_SECTION}]`, \
                         not as `{line}`"
                    ));
                }
            }
        }
        if !inside || line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            return Err(format!("{name}: `{line}` is not `key = value`"));
        };
        match key.trim() {
            "native-compositor-fixture-feature" => {
                let feature = gate_string(name, key.trim(), value.trim())?;
                if feature.is_empty()
                    || !feature
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
                {
                    return Err(format!(
                        "{name}: native fixture feature must be one ASCII feature name"
                    ));
                }
                out.native_fixture_feature = Some(feature);
            }
            "native-compositor-tests" => {
                out.native_compositor_tests =
                    gate_bool(name, "native-compositor-tests", value.trim())?;
            }
            "trusted-test-root" => {
                out.trusted_test_root = match value.split('#').next().map(str::trim) {
                    Some("\"shell\"") => Some("shell"),
                    Some("\"private\"") => Some("private"),
                    _ => gate_bool(name, "trusted-test-root", value.trim())?.then_some("1"),
                };
            }
            "clippy-all-targets" => {
                out.clippy_all_targets = gate_bool(name, "clippy-all-targets", value.trim())?;
            }
            "test-args" => out.test_args = Some(gate_string(name, "test-args", value.trim())?),
            "gate-test-args" => {
                out.gate_test_args = Some(gate_string(name, "gate-test-args", value.trim())?)
            }
            other => {
                return Err(format!(
                    "{name}: unknown [package.metadata.td-gate] key `{other}`"
                ));
            }
        }
    }
    if out.native_fixture_feature.is_some() && !out.native_compositor_tests {
        return Err(format!(
            "{name}: native fixture feature requires native-compositor-tests"
        ));
    }
    Ok(out)
}

/// A declared boolean. The first word, so a trailing `# comment` is tolerated
/// the way the rest of these manifests write one.
fn gate_bool(krate: &str, key: &str, value: &str) -> Result<bool, String> {
    // Up to a trailing comment, which TOML does not require a space before.
    // `gate_string` gets the same tolerance for free by halting at its closing
    // quote, and the two should not disagree about what a comment is.
    match value.split('#').next().unwrap_or(value).trim() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(format!(
            "{krate}: `{key}` wants true or false, got `{value}`"
        )),
    }
}

/// A declared string, read to its closing quote so a trailing comment is
/// tolerated. Empty is refused: it would render a `--` separator with nothing
/// after it and change the command for no stated reason.
fn gate_string(krate: &str, key: &str, value: &str) -> Result<String, String> {
    let rest = value
        .strip_prefix('"')
        .ok_or_else(|| format!("{krate}: `{key}` wants a quoted string, got `{value}`"))?;
    let end = rest
        .find('"')
        .ok_or_else(|| format!("{krate}: `{key}` has no closing quote: `{value}`"))?;
    let inner = rest.get(..end).unwrap_or_default();
    if inner.trim().is_empty() {
        return Err(format!("{krate}: `{key}` is empty"));
    }
    // These args are interpolated into a command string that `run_shell` hands
    // to `sh -c`, so they are VALIDATED rather than quoted: quoting would
    // change the rendered command a reader is asked to trust, and no legitimate
    // cargo flag needs a shell metacharacter. Before this commit both halves of
    // that string were Rust consts; a manifest can now contribute to it.
    if let Some(bad) = inner.chars().find(|c| !is_shell_safe(*c)) {
        return Err(format!(
            "{krate}: `{key}` may not contain `{bad}` — it is interpolated \
             into a shell command"
        ));
    }
    // `--config` hands cargo a config file or key the lock guard never reads,
    // and `-Z` unlocks unstable behaviour of the same reach; neither is a
    // test argument. Tokens are matched whole, on either side of `--`.
    if inner.split(' ').any(|token| {
        token == "--config" || token.starts_with("--config=") || token.starts_with("-Z")
    }) {
        return Err(format!(
            "{krate}: `{key}` may not carry `--config` or `-Z` — the repository's \
             cargo config is the only one a gate command reads (AGENTS.md 'Rust code')"
        ));
    }
    Ok(inner.to_string())
}

/// The characters a declared value may contribute to a `sh -c` string: enough
/// for any cargo flag, and nothing a shell acts on.
fn is_shell_safe(c: char) -> bool {
    c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '=' | ',' | '.' | '/' | '+' | ':' | ' ')
}

/// How many `[[package]]` entries the workspace lock must carry: one per
/// member, since the workspace is dependency-free. Read from the root manifest
/// so adding a member does not need a count changed here as well.
fn workspace_member_count(root: &Path) -> Result<usize, String> {
    Ok(workspace_members(root)?.len())
}

/// The workspace's member directories, as the root manifest's one-line
/// `members` array names them.
fn workspace_members(root: &Path) -> Result<Vec<String>, String> {
    let manifest = root.join("Cargo.toml");
    let text = std::fs::read_to_string(&manifest)
        .map_err(|e| format!("{} could not be read: {e}", manifest.display()))?;
    for line in text.lines() {
        let Some(rest) = line.trim().strip_prefix("members") else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('=') else {
            continue;
        };
        let Some(rest) = rest.trim_start().strip_prefix('[') else {
            return Err("root Cargo.toml `members` is not an inline array".to_string());
        };
        let Some(end) = rest.find(']') else {
            return Err("root Cargo.toml `members` does not close on its line".to_string());
        };
        let members: Vec<String> = rest
            .get(..end)
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().trim_matches('"').to_string())
            .filter(|s| !s.is_empty())
            .collect();
        if members.is_empty() {
            return Err("root Cargo.toml lists no workspace members".to_string());
        }
        return Ok(members);
    }
    Err("root Cargo.toml has no `members =` line".to_string())
}

/// Every lock this preflight answers for, and what it must carry: one
/// `[[package]]` per member for the workspace root; for a standalone crate,
/// exactly its own package plus the closure of roster crates its manifest
/// depends on by path. Both halves are derived, so a crate that gains a
/// sibling dependency edits no list here. A declared dependency that is not a
/// roster crate is refused before any lock is read: the manifests establish
/// where a path dependency points, the lock guard holds each lock to them, and
/// `--frozen` holds cargo to the lock.
///
/// Crypto uses exact reviewed pins, or on td-tls its exact local graph;
/// every other roster closure stays std-only. `--frozen` does not stand in: it
/// demands that the committed lock RESOLVE, not that it be empty.
pub(crate) fn dependency_free_locks(root: &Path) -> Result<Vec<(String, LockMembers)>, String> {
    let mut out = vec![(
        "Cargo.lock".to_string(),
        LockMembers::Count(workspace_member_count(root)?),
    )];
    let roster = discover_gate_crates(root)?;
    refuse_cargo_config_overrides(root, &roster)?;
    for krate in &roster {
        for dep in krate
            .path_dependencies
            .iter()
            .chain(krate.path_dev_dependencies.iter())
        {
            if !roster.iter().any(|other| other.name == *dep) {
                return Err(format!(
                    "{}/Cargo.toml depends on `{dep}`, which is not a `td-*` roster crate — \
                     a roster crate may depend only on a sibling roster crate by path \
                     (AGENTS.md 'Rust code'); anything else is a reviewed decision",
                    krate.name
                ));
            }
            refuse_fido_dependent(&krate.name, dep)?;
        }
    }
    for krate in &roster {
        let closure = roster_closure(&roster, &krate.name);
        let members = if crate::crypto_policy::admitted(&krate.name) {
            LockMembers::Crypto {
                own: krate.name.clone(),
                engine: crate::crypto_policy::engine(root)?,
            }
        } else {
            if closure
                .iter()
                .any(|name| crate::crypto_policy::admitted(name))
                && crate::crypto_policy::engine(root)? == crate::crypto_policy::Engine::Rustls
            {
                return Err(format!(
                    "{} may not inherit the external crypto closure",
                    krate.name
                ));
            }
            LockMembers::Roster {
                own: krate.name.clone(),
                allowed: closure,
            }
        };
        out.push((format!("{}/Cargo.lock", krate.name), members));
    }
    Ok(out)
}

/// Whether `text` names crate `name`'s DIRECTORY: `name/` with no identifier
/// character before it. The slash is what keeps `td-sh/` out of `td-shell/`;
/// the boundary before keeps it out of the store path `abc-td-sh/bin/td-sh`
/// a td-login test spells, which is no read of td-sh. The reader graph
/// asks this of every crate at once (`each_crate_dir_named`); this is the
/// one-name oracle its tests hold it to.
#[cfg(test)]
fn names_crate_dir(text: &str, name: &str) -> bool {
    let needle = format!("{name}/");
    let mut from = 0usize;
    while let Some(at) = text.get(from..).and_then(|rest| rest.find(&needle)) {
        let start = from.saturating_add(at);
        let before = text.get(..start).and_then(|s| s.chars().next_back());
        if !before.is_some_and(is_name_char) {
            return true;
        }
        from = start.saturating_add(1);
    }
    false
}

/// Calls `found` for each crate of `roster` whose directory `text` names,
/// exactly as `names_crate_dir` decides it, in one pass over `text` rather
/// than one per crate. A roster name is name characters only
/// (`discover_gate_crates` refuses any other), so `name/` with no name
/// character before it is a `/` whose whole run of name characters before
/// it is `name`. A crate may be found more than once.
fn each_crate_dir_named<'a>(
    text: &str,
    roster: &'a [GateCrate],
    mut found: impl FnMut(&'a GateCrate),
) {
    for (slash, _) in text.match_indices('/') {
        let Some(before) = text.get(..slash) else {
            continue;
        };
        let start = before
            .char_indices()
            .rev()
            .take_while(|(_, c)| is_name_char(*c))
            .last()
            .map_or(slash, |(i, _)| i);
        let Some(run) = text.get(start..slash).filter(|run| !run.is_empty()) else {
            continue;
        };
        if let Some(krate) = roster.iter().find(|k| k.name == run) {
            found(krate);
        }
    }
}

/// Whether a manifest names crate `name` as a whole word outside a `#`
/// comment — `td-boot = { path = "../td-boot" }` does, `td-booted` and a
/// comment about td-boot do not.
fn manifest_names(text: &str, name: &str) -> bool {
    for line in text.lines() {
        let code = manifest_line(line);
        let mut from = 0usize;
        while let Some(at) = code.get(from..).and_then(|rest| rest.find(name)) {
            let start = from.saturating_add(at);
            let end = start.saturating_add(name.len());
            let before = code.get(..start).and_then(|s| s.chars().next_back());
            let after = code.get(end..).and_then(|s| s.chars().next());
            if !before.is_some_and(is_name_char) && !after.is_some_and(is_name_char) {
                return true;
            }
            from = start.saturating_add(1);
        }
    }
    false
}

fn is_name_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '-'
}

/// Keep hashes inside the roster's single-line TOML strings.
fn manifest_line(line: &str) -> &str {
    if !line.contains('#') {
        return line;
    }
    let mut quote = None;
    let mut chars = line.char_indices();
    while let Some((at, ch)) = chars.next() {
        match quote {
            Some('"') if ch == '\\' => {
                chars.next();
            }
            Some(q) if q == ch => quote = None,
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch == '#' => return line.get(..at).unwrap_or(line),
            _ => {}
        }
    }
    line
}

/// The files a manifest declares by a `path` or custom `build` line, outside
/// `#` comments, as spelled: `[[bin]]`, `[lib]`, `[[test]]` and the rest all
/// place a target this way. A dependency's `path` on its own line is returned
/// too and is a directory, which the caller tells apart; one inside an inline
/// table is not, and is a dependency by construction.
fn manifest_target_paths(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for line in text.lines() {
        let Some((key, value)) = manifest_line(line).split_once('=') else {
            continue;
        };
        if !matches!(toml_string(key).unwrap_or(key.trim()), "path" | "build") {
            continue;
        }
        let value = value.trim();
        let Some(quote @ ('"' | '\'')) = value.chars().next() else {
            continue;
        };
        if let Some(inner) = value
            .strip_prefix(quote)
            .and_then(|s| s.strip_suffix(quote))
            .filter(|s| !s.is_empty())
        {
            out.push(inner.to_string());
        }
    }
    out
}

/// Every `.rs` under `dir`, `//` comments stripped, one file after another
/// with a newline between them; empty for a directory that is absent. Absent
/// is the ONLY tolerated failure: a directory that cannot be listed or a
/// file that cannot be read is an error, never "reads nothing" — a scan over
/// a tree it could not read would be the dispatcher narrowing its own
/// coverage. `required` makes an absent or empty tree an error too. A symlink
/// the walk meets is an error: the entry's own type does not follow one, so
/// a link to a directory would drop a subtree and a link to a file the file,
/// and either is this scan reading less than it reports. The root itself is
/// opened by `read_dir`, which follows a link there and so reads more, not
/// less.
fn source_files_under(dir: &Path, required: bool) -> Result<Vec<PathBuf>, String> {
    let mut files: Vec<PathBuf> = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(d) = pending.pop() {
        let entries = match std::fs::read_dir(&d) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && d == dir => break,
            Err(e) => return Err(format!("{} could not be listed: {e}", d.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{} could not be listed: {e}", d.display()))?;
            let path = entry.path();
            let kind = entry
                .file_type()
                .map_err(|e| format!("{} could not be typed: {e}", path.display()))?;
            if kind.is_symlink() {
                return Err(format!(
                    "{} is a symlink in a scanned source tree",
                    path.display()
                ));
            }
            if kind.is_dir() {
                pending.push(path);
            } else if path.extension().is_some_and(|e| e == "rs") {
                files.push(path);
            }
        }
    }
    files.sort();
    if required && files.is_empty() {
        return Err(format!("no sources under {}", dir.display()));
    }
    Ok(files)
}

#[cfg(test)]
fn sources_under(dir: &Path, required: bool) -> Result<String, String> {
    let files = source_files_under(dir, required)?;
    let mut out = String::new();
    for f in &files {
        let raw = std::fs::read_to_string(f)
            .map_err(|e| format!("{} could not be read: {e}", f.display()))?;
        out.push_str(&strip_line_comments(&raw));
        out.push('\n');
    }
    Ok(out)
}

/// Retain origins so local includes outside the ordinary .rs walk can be read.
fn crate_reader_files(root: &Path, reader: &GateCrate) -> Result<(Vec<PathBuf>, String), String> {
    let base = root.join(&reader.name);
    let mut files = source_files_under(&base.join("src"), true)?;
    for sub in ["tests", "examples", "benches"] {
        files.extend(source_files_under(&base.join(sub), false)?);
    }
    let build_rs = base.join("build.rs");
    if build_rs.is_file() {
        files.push(build_rs);
    }
    let manifest_path = base.join("Cargo.toml");
    let manifest = std::fs::read_to_string(&manifest_path)
        .map_err(|e| format!("{} could not be read: {e}", manifest_path.display()))?;
    for target in manifest_target_paths(&manifest) {
        let path = base.join(target);
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => continue,
            Ok(_) => files.push(path),
            Err(e) => return Err(format!("{} could not be inspected: {e}", path.display())),
        }
    }
    Ok((files, manifest))
}

/// The complete source and manifest inputs used by reader selection, and
/// whether local embedded inputs were resolved well enough to narrow an edge.
fn crate_reader_scope_inputs(
    root: &Path,
    reader: &GateCrate,
    scope: source_reads::Scope<'_>,
) -> Result<(String, String, bool), String> {
    let (files, manifest) = crate_reader_files(root, reader)?;
    let inactive = reader.native_fixture_feature.is_none()
        && source_reads::host_target_recipe_inactive(&manifest);
    let (text, complete) =
        source_reads::consumer_inputs(root, &reader.name, files, inactive, scope)?;
    Ok((text, manifest, complete))
}

fn crate_reader_inputs(root: &Path, reader: &GateCrate) -> Result<(String, String), String> {
    let (files, manifest) = crate_reader_files(root, reader)?;
    let mut text = String::new();
    for path in files {
        let raw = std::fs::read_to_string(&path)
            .map_err(|e| format!("{} could not be read: {e}", path.display()))?;
        text.push_str(&strip_line_comments(&raw));
        text.push('\n');
    }
    Ok((text, manifest))
}

/// Complete definition paths and directory fragments may name recipe
/// inputs. Complete paths to other recipe files do not. Splitting at quotes
/// also widens for raw strings; escapes and parent traversal stay uncertain.
fn may_read_recipe_definitions(text: &str) -> bool {
    if joined_quoted(text).contains("recipes/src/recipes") {
        return true;
    }
    for fragment in text.split('"') {
        if fragment.contains("recipes/src/recipes") || fragment.contains("recipes\\") {
            return true;
        }
        let mut saw_recipe = false;
        let mut previous = "";
        for component in fragment.split('/') {
            if component == "recipes" {
                saw_recipe = true;
            }
            if saw_recipe && component == ".." {
                return true;
            }
            if previous == "recipes"
                && (component.ends_with(".rs") || component.ends_with(".config"))
            {
                return true;
            }
            previous = component;
        }
        if saw_recipe && (fragment.ends_with('/') || !previous.contains('.')) {
            return true;
        }
    }
    false
}

/// For each roster crate, the roster crates that read its files and so build
/// or test differently when it changes. A reader is a crate that NAMES the
/// other's directory anywhere in its sources outside `//` comments — `src`,
/// `tests`, `examples`, `benches`, `build.rs`, and every target its manifest
/// declares by `path` outside those directories, td-compositor's two `tools/`
/// importers today, since a `#[cfg(test)]` include or a tool binary is still
/// a build the preflight runs — or names the crate in its manifest outside a
/// `#` comment, which is what a path dependency does.
///
/// Naming, rather than a list of the forms a read can take, because that list
/// is open: `#[path]`, `include_str!`, `include!`, a `read_to_string` over a
/// path built two lines earlier, a `concat!`. Every one of them spells the
/// directory in a string, and rustfmt may put that string on any line, so a
/// rule that wanted the reading form and the path on one line missed a
/// wrapped argument (review's finding). A name in an error message counts
/// too, and only widens the run, which is the cheap direction. A crate is
/// never its own reader. td-portal imports the profile from td-keyboard
/// and td-busd through `#[path]`, td-install out of td-boot, td-setup through
/// its td-install path dependency, td-jail's tests
/// `include_str!` td-busd's spec and transport source, and td-login names
/// td-busd's directory in a test's argument string, which is no read at all
/// and only widens.
#[derive(Default)]
struct CrateReaderGraph {
    readers: Vec<(String, Vec<String>)>,
    recipe_definitions: bool,
    /// Roster crates that may read the evaluator's sources.
    evaluator_readers: Vec<String>,
}

/// Whether text names the evaluator's source tree, or may reach it through
/// a recipe-directory path whose target cannot be told from its fragments.
fn may_read_evaluator(text: &str) -> bool {
    let quoted = joined_quoted(text);
    [text, quoted.as_str()]
        .iter()
        .any(|t| t.contains("recipes/src/bin") || t.contains("td_recipe_eval"))
        || may_read_recipe_definitions(text)
}

/// Every quoted fragment of `text`, concatenated: concatenation can split a
/// directory name itself. Joining unrelated literals may widen, which is the
/// safe direction.
fn joined_quoted(text: &str) -> String {
    text.split('"')
        .enumerate()
        .filter_map(|(i, part)| (i % 2 == 1).then_some(part))
        .collect()
}

// td-mta's tests run the td-db-server that its test wrapper builds, which
// no manifest of td-mta names.
fn mail_fixture(reader: &str, input: &str) -> bool {
    reader == "td-mta" && input == "td-db-server"
}

// They are given td-mail too, for its command line. What td-mail draws with
// decides nothing there, so only a change of td-mail's own files counts.
fn mail_client(reader: &str, input: &str) -> bool {
    reader == "td-mta" && input == "td-mail"
}

fn crate_reader_graph(root: &Path, roster: &[GateCrate]) -> Result<CrateReaderGraph, String> {
    let mut out: Vec<(String, Vec<String>)> = roster
        .iter()
        .map(|c| (c.name.clone(), Vec::new()))
        .collect();
    let mut recipe_definitions = false;
    let mut evaluator_readers = Vec::new();
    for reader in roster {
        let (text, manifest) = crate_reader_inputs(root, reader)?;
        let manifest_code = || manifest.lines().map(manifest_line);
        // These reads sit outside the roster graph and require every crate leg.
        recipe_definitions |=
            may_read_recipe_definitions(&text) || manifest_code().any(may_read_recipe_definitions);
        if may_read_evaluator(&text) || manifest_code().any(may_read_evaluator) {
            evaluator_readers.push(reader.name.clone());
        }
        // A roster crate can source-mount boot_info without naming the
        // calendar file that boot_info itself mounts from outside engine.
        let reads_boot_dates = text.contains("engine/src/boot_info.rs");
        each_crate_dir_named(&text, roster, |read| {
            if read.name != reader.name {
                if let Some((_, readers)) = out.iter_mut().find(|(n, _)| *n == read.name) {
                    push_unique(readers, &reader.name);
                }
            }
        });
        for read in roster {
            if read.name == reader.name {
                continue;
            }
            if manifest_names(&manifest, &read.name)
                || (reads_boot_dates && read.name == "td-calendar")
                || (reader.native_compositor_tests && read.name == "td-compositor")
                || mail_fixture(&reader.name, &read.name)
                || mail_client(&reader.name, &read.name)
            {
                if let Some((_, readers)) = out.iter_mut().find(|(n, _)| *n == read.name) {
                    push_unique(readers, &reader.name);
                }
            }
        }
    }
    Ok(CrateReaderGraph {
        readers: out,
        recipe_definitions,
        evaluator_readers,
    })
}

#[cfg(test)]
fn crate_readers(root: &Path, roster: &[GateCrate]) -> Result<Vec<(String, Vec<String>)>, String> {
    Ok(crate_reader_graph(root, roster)?.readers)
}

/// What a closure reads of a crate that names another: its source, its
/// manifest and whether every local import of it was followed.
struct ConsumerInputs {
    source: source_reads::Source,
    manifest: String,
    complete: bool,
}

type Consumers = std::collections::BTreeMap<String, ConsumerInputs>;

/// Kept by operations that hold the source tree still while selecting checks.
#[derive(Default)]
struct ReaderGraphMemo {
    root: Option<PathBuf>,
    roster: Vec<GateCrate>,
    graph: CrateReaderGraph,
    /// The consumers a closure has read.
    consumers: Consumers,
    /// The readers of each outside document asked about.
    documents: Vec<(String, Vec<String>)>,
}

impl ReaderGraphMemo {
    fn graph(&mut self, root: &Path, roster: &[GateCrate]) -> Result<&CrateReaderGraph, String> {
        if self.root.as_deref() != Some(root) || self.roster != roster {
            let graph = crate_reader_graph(root, roster)?;
            *self = Self {
                root: Some(root.to_path_buf()),
                roster: roster.to_vec(),
                graph,
                consumers: Consumers::new(),
                documents: Vec::new(),
            };
        }
        Ok(&self.graph)
    }

    /// `graph`, and the consumers read for it so far.
    fn closure(
        &mut self,
        root: &Path,
        roster: &[GateCrate],
    ) -> Result<(&CrateReaderGraph, &mut Consumers), String> {
        self.graph(root, roster)?;
        Ok((&self.graph, &mut self.consumers))
    }

    fn document_readers(
        &mut self,
        admission: &allocation::Alloc,
        root: &Path,
        roster: &[GateCrate],
        document: &str,
    ) -> Result<&[String], String> {
        self.graph(root, roster)?;
        let at = match self.documents.iter().position(|(held, _)| held == document) {
            Some(at) => at,
            None => {
                let readers = document_readers(admission, root, roster, document)?;
                let held = allocation::string_in(admission, document).map_err(|_| String::new())?;
                allocation::push_in(admission, &mut self.documents, (held, readers))
                    .map_err(|_| String::new())?;
                self.documents.len().saturating_sub(1)
            }
        };
        Ok(self
            .documents
            .get(at)
            .map(|(_, readers)| readers.as_slice())
            .ok_or("a document's readers were not kept")?)
    }
}

/// Files under `builder/src` that are NOT the build engine, and so do not owe
/// the from-source behavioural tier the rest of that directory does.
///
/// `builder/src/*` is otherwise one blanket rule, correctly: `sandbox.rs`,
/// the store and recipe evaluation are exactly what the from-source
/// rungs exercise. `ready.rs` is a branch gate — it parses commit messages and
/// shells out to git, is reached only from `td-builder ready`, and imports one
/// engine module. Nothing a rung runs can observe it.
///
/// `affected.rs` is deliberately NOT here, though the same could be said of its
/// dependencies: it DECIDES which checks run, so exempting it would let the
/// dispatcher narrow its own coverage with the tier that would have caught it
/// switched off.
///
/// The verdict memo's host-only set, `engine_set::HOST_ONLY`, is a different
/// question — what a check's own run can execute, which never includes the
/// dispatcher — and wider; `engine_sources_never_name_a_host_only_module`
/// pins that one.
///
/// Checked against the tree rather than trusted, in
/// `host_only_sources_are_not_reachable_from_the_engine`.
const HOST_ONLY_ENGINE_SOURCES: &[&str] = &["builder/src/ready.rs"];

// Mail-only changes keep workspace checks. A graph change restores the full Cargo pass.
const MAIL_EDGES: &[&str] = &[
    "td-acme",
    "td-alloc",
    "td-calendar",
    "td-civil",
    "td-crypto",
    "td-db-client",
    "td-db-server",
    "td-db-types",
    "td-encoding",
    "td-fs",
    "td-header",
    "td-html",
    "td-http",
    "td-json",
    "td-mail",
    "td-mime",
    "td-mta-schema",
    "td-nfc",
    "td-postgres",
    "td-transport",
];

// The forge reads td-git. Keep both sides pinned even when the
// change only selects the consumer.
const FORGE_EDGES: &[(&str, &[&str])] = &[
    (
        "td-forge",
        &[
            "td-alloc",
            "td-db-client",
            "td-db-server",
            "td-db-types",
            "td-encoding",
            "td-fs",
            "td-git",
            "td-inflate",
            "td-primitives",
        ],
    ),
    (
        "td-git",
        &["td-alloc", "td-encoding", "td-inflate", "td-std"],
    ),
];

fn regular_source(root: &Path, path: &str) -> bool {
    root.to_str().is_some_and(|root| {
        let mut file = [0; 4096];
        allocation::format_into(&mut file, format_args!("{root}/{path}"))
            .is_ok_and(|p| Path::new(p).symlink_metadata().is_ok_and(|m| m.is_file()))
    })
}

fn forge_only(root: &Path, changed: &[String], selected: &[String]) -> bool {
    selected.iter().any(|c| c == "td-forge")
        && selected
            .iter()
            .all(|c| matches!(c.as_str(), "td-forge" | "td-git"))
        && changed.iter().all(|path| {
            let source = path.split_once('/').is_some_and(|(owner, file)| {
                matches!(owner, "td-forge" | "td-git")
                    && (file.starts_with("src/") || file.starts_with("tests/"))
                    && file.ends_with(".rs")
            });
            source && regular_source(root, path)
        })
}

fn pinned_edges(readers: &[(String, Vec<String>)], name: &str, pinned: &[&str]) -> bool {
    let mut count = 0;
    for (read, consumers) in readers {
        if consumers.iter().any(|c| c == name) {
            if !pinned.contains(&read.as_str()) {
                return false;
            }
            count += 1;
        }
    }
    count == pinned.len()
}

fn mapped_path(root: &Path, roster: &Result<Vec<GateCrate>, String>, path: &str) -> bool {
    let mut selection = Selection::default();
    map_path(root, roster, path, &mut selection);
    !selection.preflights.is_empty() || !selection.targets.is_empty() || !selection.notes.is_empty()
}

/// Branch selection drops ignored paths. Journal comparisons supply
/// their entire validated delta directly to `narrow_cargo_commands`.
fn cargo_test_cmds(
    admission: &allocation::Alloc,
    memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    changed: &[String],
) -> Result<Vec<CargoLeg>, String> {
    let roster = discover_gate_crates(root);
    match roster {
        Ok(ref crates) => {
            let active: Vec<_> = changed
                .iter()
                .filter(|path| mapped_path(root, &roster, path))
                .cloned()
                .collect();
            narrow_cargo_commands(admission, memo, root, crates, &active)
        }
        Err(error) => Err(error),
    }
}

/// The subset of the derived command list a diff over `changed` can actually
/// invalidate.
///
/// The workspace commands run unless reader closure leaves only the
/// forge group with exactly the pinned dependencies.
/// A source change that alters that graph must still reach the
/// workspace's exact graph assertions, which name the crate once it reads
/// another. Otherwise `recipes` embeds target crate sources and can be redded,
/// and the builder's tests read pinned source rosters. A path
/// names the roster crate whose directory holds it; that crate's commands
/// run, and so do those of every crate that READS it — closed transitively,
/// since a reader of a reader saw the change too. Flat recipe definitions and
/// builder files no crate leg observes owe the workspace commands; evaluator
/// sources owe them and the crates naming the evaluator's tree. Anything
/// the rule does not recognise — shared recipe machinery, a crate-leg builder
/// source, shared engine code, an unmapped path, a `..`, an empty diff —
/// takes the whole list, so every unknown fails safe.
fn narrow_cargo_commands(
    admission: &allocation::Alloc,
    memo: Option<&mut ReaderGraphMemo>,
    root: &Path,
    roster: &[GateCrate],
    changed: &[String],
) -> Result<Vec<CargoLeg>, String> {
    let mut all = cargo_test_cmds_all(admission, root)?;
    let Some(mut selected) = changed_roster_crates(roster, changed) else {
        return Ok(all);
    };
    let mut own = ReaderGraphMemo::default();
    let memo = memo.unwrap_or(&mut own);
    for document in changed.iter().filter(|p| outside_document(roster, p)) {
        for reader in memo.document_readers(admission, root, roster, document)? {
            push_unique(&mut selected, reader);
        }
    }
    let private_compositor = selected.iter().any(|s| s == "td-compositor")
        && changed.iter().all(|p| {
            PRIVATE_COMPOSITOR_SOURCES.contains(&p.as_str())
                || (p.starts_with("td-agent/src/") && p.ends_with(".rs"))
        });
    if private_compositor {
        if !changed.iter().all(|p| regular_source(root, p))
            || compositor_source_reader(root, roster, changed)?
        {
            return Ok(all);
        }
        selected.retain(|s| s != "td-compositor");
        if selected.is_empty() {
            // Only the native commands launch this checkout's compositor.
            all.retain(|cmd| {
                matches!(cmd.member_name(), None | Some("td-compositor"))
                    || cmd.action == CargoAction::Native
            });
            return Ok(all);
        }
    }
    let (graph, consumers) = memo.closure(root, roster)?;
    if changed.iter().any(|p| recipe_definition(p)) && graph.recipe_definitions {
        return Ok(all);
    }
    if changed
        .iter()
        .any(|p| CONTROL_ENGINE_SOURCES.contains(&p.as_str()))
        && (changed
            .iter()
            .any(|p| CONTROL_ENGINE_SOURCES.contains(&p.as_str()) && !regular_source(root, p))
            || control_engine_reader(root, roster)?)
    {
        return Ok(all);
    }
    if changed.iter().any(|p| evaluator_source(p)) {
        for reader in &graph.evaluator_readers {
            push_unique(&mut selected, reader);
        }
    }
    let readers = &graph.readers;
    close_over_changed_readers(root, roster, &mut selected, readers, consumers, changed)?;
    if private_compositor {
        // The agent's own readers still close over the entire graph,
        // including the compositor if the agent independently reaches it.
        push_unique(&mut selected, "td-compositor");
    }
    let mail = matches!(selected.as_slice(), [only] if only == "td-mta");
    let forge = forge_only(root, changed, &selected);
    if (mail && !pinned_edges(readers, "td-mta", MAIL_EDGES))
        || (forge
            && (graph.recipe_definitions
                || graph
                    .evaluator_readers
                    .iter()
                    .any(|c| matches!(c.as_str(), "td-forge" | "td-git"))
                || !all.iter().any(|cmd| {
                    cmd.action == CargoAction::NoStd && cmd.member_name() == Some("td-git")
                })
                || all.iter().any(|cmd| {
                    cmd.action == CargoAction::NoStd && cmd.member_name() == Some("td-forge")
                })
                || !FORGE_EDGES
                    .iter()
                    .all(|(name, pins)| pinned_edges(readers, name, pins))))
    {
        return Ok(all);
    }
    // If selection names an unknown crate keep all legs.
    if selected
        .iter()
        .all(|s| all.iter().any(|c| c.member_name() == Some(s.as_str())))
    {
        all.retain(|cmd| match cmd.member_name() {
            Some(c) => {
                selected.iter().any(|s| s == c)
                    || (private_compositor && cmd.action == CargoAction::Native)
            }
            None => !forge || cmd.action == CargoAction::Format,
        });
    }
    Ok(all)
}

/// The builder files that decide how a roster crate's legs are built or
/// what they check, or that run code only a crate leg reaches: the roster,
/// its commands and lock guards (`affected.rs`, which `main.rs` dispatches
/// `gate-crates` to in one line), the crypto admission, its cargo driver
/// and vendor preparation (`host_bin.rs`), the compiled libraries it
/// shares (`rustc_cache.rs`), the native compositor test driver, the check spine, the Cargo gate declaration,
/// and the test runner's trusted-root path (`run_capped.rs`, `test_root.rs`
/// and the `sandbox.rs` and `sys.rs` it enters), which only crates that
/// opt in take. A change to one of these takes every crate's legs; any
/// other builder file is the builder's own, and its workspace legs test it.
const CRATE_LEG_SOURCES: &[&str] = &[
    "builder/src/allocation_guard.rs",
    "builder/src/affected/crate_view.rs",
    "builder/src/affected/no_std.rs",
    "builder/src/affected/source_reads.rs",
    "builder/src/affected/step_keys.rs",
    "builder/src/affected.rs",
    "builder/src/check_loop.rs",
    "builder/src/crypto_build.rs",
    "builder/src/crypto_isolated.rs",
    "builder/src/crypto_musl.rs",
    "builder/src/crypto_policy.rs",
    "builder/src/crypto_portable.rs",
    "builder/src/gate_defs/325-cargo-test.rs",
    "builder/src/host_bin.rs",
    "builder/src/native_tests.rs",
    "builder/src/run_capped.rs",
    "builder/src/rustc_cache.rs",
    "builder/src/sandbox.rs",
    "builder/src/sys.rs",
    "builder/src/test_root.rs",
];

/// A builder path no crate leg can observe: its workspace legs, which run
/// whenever crate legs are narrowed, are the whole of what it owes.
fn builder_workspace_only(p: &str) -> bool {
    (p.starts_with("builder/src/") || p == "builder/Cargo.toml") && !CRATE_LEG_SOURCES.contains(&p)
}

/// Private implementation modules, excluding the shared VM wire codec.
const PRIVATE_COMPOSITOR_SOURCES: &[&str] = &[
    "td-compositor/src/bar.rs",
    "td-compositor/src/desktop_prompt.rs",
    "td-compositor/src/desktop_tools.rs",
    "td-compositor/src/drm.rs",
    "td-compositor/src/gpu.rs",
    "td-compositor/src/runtime.rs",
    "td-compositor/src/scene.rs",
    "td-compositor/src/screenshot.rs",
];

fn compositor_source_reader(
    root: &Path,
    roster: &[GateCrate],
    changed: &[String],
) -> Result<bool, String> {
    for reader in roster {
        if reader.name == "td-compositor" {
            continue;
        }
        let (text, manifest, complete) = crate_reader_scope_inputs(
            root,
            reader,
            source_reads::Scope::Workspace(roster, "td-compositor"),
        )?;
        // Metadata for sparse reviews stages the entire directory.
        let dependency = manifest
            .lines()
            .map(manifest_line)
            .any(|line| line.contains("td-compositor"));
        if !complete || dependency || may_read_compositor(&reader.name, &text, changed) {
            return Ok(true);
        }
    }
    Ok(false)
}

fn may_read_compositor(reader: &str, text: &str, changed: &[String]) -> bool {
    if source_reads::split_directory(text, "td-compositor") {
        return true;
    }
    if !text.contains("td-compositor") {
        return false;
    }
    let quoted = joined_quoted(text);
    if changed.iter().any(|path| {
        path.starts_with("td-compositor/")
            && path
                .rsplit('/')
                .next()
                .is_some_and(|file| text.contains(file) || quoted.contains(file))
    }) {
        return true;
    }
    // A bare component can be joined to a filename. The existing literals
    // are the service name, process checks and temporary runtime directories.
    let bare = text.matches("\"td-compositor\"").count();
    if bare != 0
        && !match reader {
            "td-seatd" => {
                bare == 3
                    && text.contains(r#"COMPOSITOR_RUNTIME_NAME: &str = "td-compositor""#)
                    && text.matches(r#"run.join("td-compositor")"#).count() == 2
            }
            "td-authd" => {
                bare == 1
                    && text.contains(
                        "\"td-login\",\n        \"td-compositor\",\n        \"td-taskmgr\",",
                    )
            }
            "td-secret" => bare == 1 && text.contains(r#"runs(process, "td-compositor", "run")"#),
            _ => false,
        }
    {
        return true;
    }
    text.match_indices("td-compositor").any(|(at, name)| {
        let (Some(before), Some(after)) =
            (text.get(..at), text.get(at.saturating_add(name.len())..))
        else {
            return true;
        };
        uncertain_compositor_path(reader, before, after)
    })
}

fn uncertain_compositor_path(reader: &str, before: &str, after: &str) -> bool {
    let prefix = before.rsplit('"').next().unwrap_or("");
    let tail = after.split('"').next().unwrap_or("");
    if tail.contains("td-compositor") || tail.contains("..") {
        return true;
    }
    if tail.is_empty() {
        return !matches!(prefix, "" | "run/" | "/run/" | "/bin/" | "bin/")
            && !prefix.ends_with("explicitly built ");
    }
    if ((prefix.ends_with("/run/") || prefix == "run/")
        && (tail.starts_with("/1000") || tail.starts_with("/{uid}/")))
        || tail == "/1000" && reader == "td-seatd" && before.ends_with(r#"run.join(""#)
    {
        return false;
    }
    if !tail.starts_with('/') {
        return !tail.starts_with("'s") && !tail.starts_with(' ');
    }
    match tail {
        "/src/main.rs pins" => {
            reader != "td-secret"
                || !prefix.ends_with("reconcile td-authd/tests/confinement.rs and ")
        }
        "/src/vm_wire.rs" => {
            // A runtime Path can ascend from a shared file to its
            // siblings. Only accept the known literal import forms.
            // Escape the quotes so the builder fingerprint scan sees
            // these as patterns, not imports of parent directories.
            !before.ends_with("include_str!(\"../../")
                && !before.ends_with("#[path = \"../../")
                && !before.ends_with("#[path = \"../../../")
                && !(reader == "td-vm-guest"
                    && before.ends_with(
                        "#[cfg_attr(\n    not(feature = \"target-recipe\"),\n    path = \"../../",
                    ))
        }
        _ => true,
    }
}

/// Control-plane modules outside the crate-leg drivers and the engine
/// modules mounted by roster crates. Any new roster read cancels this rule.
const CONTROL_ENGINE_SOURCES: &[&str] = &[
    "engine/src/application_spec.rs",
    "engine/src/build_step.rs",
    "engine/src/debian_root.rs",
    "engine/src/dynamic_application.rs",
    "engine/src/local_source.rs",
    "engine/src/ostree_deploy.rs",
];

/// Check compiled imports as well as the ordinary roster walk, but pay
/// for this scan only when an engine exemption would actually be used.
fn control_engine_reader(root: &Path, roster: &[GateCrate]) -> Result<bool, String> {
    for reader in roster {
        let (text, manifest, complete) = crate_reader_scope_inputs(
            root,
            reader,
            source_reads::Scope::Workspace(roster, "engine"),
        )?;
        if !complete
            || may_read_control_engine(&reader.name, &text)
            || manifest
                .lines()
                .map(manifest_line)
                .any(|line| may_read_control_engine("", line))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn may_read_control_engine(reader: &str, text: &str) -> bool {
    let quoted = joined_quoted(text);
    if [text, quoted.as_str()].iter().any(|t| {
        CONTROL_ENGINE_SOURCES
            .iter()
            .any(|path| path.rsplit('/').next().is_some_and(|name| t.contains(name)))
    }) || source_reads::concat_matches(text, |joined| {
        joined.ends_with("/engine") || joined == "engine" || ambiguous_engine_path(joined)
    }) {
        return true;
    }
    // Pin existing bare literals (an oracle label and two source fixtures).
    // Another component may be joined to a runtime filename.
    if text.contains("\"engine\"") {
        let known = match reader {
            "td-db" => "Oracle::Engine => \"engine\",",
            "td-jail" => "\"td-busd\"\n                        } else {\n                            \"engine\"",
            "td-util" => "_ => (\"engine\", *file),",
            _ => return true,
        };
        if !text.contains(known) || text.matches("\"engine\"").count() != 1 {
            return true;
        }
    }
    // Review metadata stages the directory, independently of what Cargo reads.
    (text.contains("/engine\"") && !text.trim_start().starts_with("source-inputs = "))
        || ambiguous_engine_path(text)
}

fn ambiguous_engine_path(text: &str) -> bool {
    if text.contains("engine\\") {
        return true;
    }
    text.split("engine/").skip(1).any(|tail| {
        let Some((path, _)) = tail.split_once('"') else {
            return true;
        };
        let Some(file) = path
            .trim_end_matches('\\')
            .strip_prefix("src/")
            .and_then(|p| p.strip_suffix(".rs"))
        else {
            return true;
        };
        file == "lib"
            || file.is_empty()
            || !file.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
    })
}

/// The flat recipe registry compiles definitions in the workspace; target
/// builds remain covered by the separately scoped recipe-checks gate. The
/// evaluator is a workspace binary too, and owes beyond its workspace legs
/// only the crates that read its sources.
fn workspace_only_change(p: &str) -> bool {
    builder_workspace_only(p)
        || CONTROL_ENGINE_SOURCES.contains(&p)
        || recipe_definition(p)
        || evaluator_source(p)
}

/// A document no roster crate holds.
fn outside_document(roster: &[GateCrate], path: &str) -> bool {
    path.ends_with(".md")
        && !path.contains("..")
        && !path
            .split_once('/')
            .is_some_and(|(owner, _)| roster.iter().any(|c| c.name == owner))
}

/// What decides whether a crate may read a document: its sources, with what
/// they mount, and its manifest.
struct DocumentScan {
    text: String,
    manifest: String,
    complete: bool,
}

impl DocumentScan {
    fn of(root: &Path, roster: &[GateCrate], reader: &GateCrate) -> Result<Self, String> {
        let (text, manifest, complete) =
            crate_reader_scope_inputs(root, reader, source_reads::Scope::Workspace(roster, ""))?;
        Ok(Self {
            text,
            manifest,
            complete,
        })
    }

    /// `document`'s name or top directory is in them, or they cannot be
    /// scanned completely.
    fn may_read(&self, admission: &allocation::Alloc, document: &str) -> Result<bool, String> {
        Ok(!self.complete
            || may_read_document(&self.text, document)
            || concat_may_read(admission, &self.text, document)?
            || self
                .manifest
                .lines()
                .map(manifest_line)
                .any(|line| may_read_document(line, document)))
    }
}

/// The crates that may read `document`.
fn document_readers(
    admission: &allocation::Alloc,
    root: &Path,
    roster: &[GateCrate],
    document: &str,
) -> Result<Vec<String>, String> {
    let mut readers = Vec::new();
    for reader in roster {
        if DocumentScan::of(root, roster, reader)?.may_read(admission, document)? {
            push_unique(&mut readers, &reader.name);
        }
    }
    Ok(readers)
}

/// Whether a `concat!` call of `text` may put the document's name, its top
/// directory or a document's extension together: its literals joined, with
/// a quote for every other argument. A call this cannot follow may.
fn concat_may_read(
    admission: &allocation::Alloc,
    text: &str,
    document: &str,
) -> Result<bool, String> {
    let mut joined = String::new();
    for tail in text.split("concat!").skip(1) {
        joined.clear();
        if !join_concat(admission, tail.trim_start(), &mut joined)?
            || may_read_document(&joined, document)
            || joined.split('"').any(|part| part == "md")
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The arguments of the `concat!` call whose delimiter starts `tail`, or
/// false where it does not end as one.
fn join_concat(
    admission: &allocation::Alloc,
    tail: &str,
    joined: &mut String,
) -> Result<bool, String> {
    let mut depth = 0usize;
    let mut at = 0usize;
    while let Some(rest) = tail.get(at..) {
        let Some(c) = rest.chars().next() else {
            break;
        };
        let literal = matches!(c, '"' | 'r' | 'b')
            .then(|| td_engine::embed_scan::string_literal_span(rest))
            .flatten();
        let (part, len) = match (literal, c) {
            (Some((body, len)), _) => (if depth == 1 { body } else { "" }, len),
            (None, '(' | '[' | '{') => {
                depth = depth.saturating_add(1);
                ("", 1)
            }
            (None, ')' | ']' | '}') => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Ok(true);
                }
                // A nested call's value takes its place.
                ("\"", 1)
            }
            (None, '\'') => match td_engine::embed_scan::char_literal_len(rest) {
                len @ 3.. => (rest.get(1..len.saturating_sub(1)).unwrap_or(""), len),
                _ => ("\"", 1),
            },
            (None, _) => ("", c.len_utf8()),
        };
        if depth == 0 {
            break;
        }
        allocation::push_str_in(admission, joined, part).map_err(|_| String::new())?;
        at = at.saturating_add(len.max(1));
    }
    Ok(false)
}

/// Whether `text` names the document or its top directory, or holds a
/// document's extension apart from a name.
fn may_read_document(text: &str, document: &str) -> bool {
    let name = document.rsplit('/').next().unwrap_or(document);
    text.contains(name)
        || document
            .split_once('/')
            .is_some_and(|(top, _)| names_directory(text, top))
        || ["\"md\"", "'md'"].iter().any(|part| text.contains(part))
        || text.match_indices(".md").any(|(at, _)| {
            !text
                .get(..at)
                .and_then(|s| s.bytes().next_back())
                .is_some_and(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
}

/// `dir` as a whole path component: `net/` and `"net"`, not `td-net/`.
fn names_directory(text: &str, dir: &str) -> bool {
    let edge = |b: Option<u8>| matches!(b, None | Some(b'/' | b'"' | b'\''));
    text.match_indices(dir).any(|(at, _)| {
        edge(text.get(..at).and_then(|s| s.bytes().next_back()))
            && edge(
                text.get(at.saturating_add(dir.len())..)
                    .and_then(|s| s.bytes().next()),
            )
    })
}

/// `td-recipe-eval`'s own tree: its entry file and the `td_recipe_eval`
/// modules, checks and fixtures beside it.
fn evaluator_source(p: &str) -> bool {
    p.strip_prefix("recipes/src/bin/")
        .is_some_and(|rest| rest == "td-recipe-eval.rs" || rest.starts_with("td_recipe_eval/"))
}

fn recipe_definition(p: &str) -> bool {
    let Some(stem) = p.strip_prefix("recipes/src/recipes/").and_then(|file| {
        file.strip_suffix(".rs")
            .or_else(|| file.strip_suffix(".config"))
    }) else {
        return false;
    };
    stem.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && stem
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !matches!(stem, "crate" | "self" | "super")
}

/// The roster crates a change is confined to, in first-seen order, or None
/// where any path is neither inside one nor workspace-only: shared recipes,
/// shared engine code, a crate-leg builder source, an unmapped file, an
/// empty diff, or a `..`. Refuse traversal rather than resolve it, since
/// `td-review/../td-sh/x.rs` starts with
/// one crate and names another (git never emits one, so it is reachable only
/// through `--path`). A workspace-only path, or the allocation debt
/// inventory, or a document outside the crates, selects no crate, so a diff
/// of only those is `Some` of none: the workspace legs alone.
fn changed_roster_crates(roster: &[GateCrate], changed: &[String]) -> Option<Vec<String>> {
    let mut selected: Vec<String> = Vec::new();
    let mut workspace_only = false;
    let mut inventory = false;
    for p in changed {
        if p.contains("..") {
            return None;
        }
        if p == "net/src/infra/syntax.rs" {
            push_unique(&mut selected, "td-infra");
            continue;
        }
        // The workspace's tests read the whole tree. The narrowing adds the
        // crates that may read the document.
        if workspace_only_change(p) || outside_document(roster, p) {
            workspace_only = true;
            continue;
        }
        // The guard runs before every cargo command; it owes nothing more,
        // and does not cost a narrowed crate its workspace exemption.
        if crate::allocation_guard::is_record(p) {
            inventory = true;
            continue;
        }
        // The separator matters: `td-reviewer/x` is not `td-review/x`.
        let owner = roster
            .iter()
            .find(|c| p.starts_with(&c.name) && p.as_bytes().get(c.name.len()) == Some(&b'/'))?;
        push_unique(&mut selected, &owner.name);
    }
    (workspace_only || inventory || !selected.is_empty()).then_some(selected)
}

/// A changed source file: an existing `.rs` file under `owner`'s `src/` or
/// `tests/`. Any other path may decide more than its own text.
fn exact_source(root: &Path, owner: &str, path: &str) -> bool {
    path.strip_prefix(owner)
        .and_then(|rest| rest.strip_prefix('/'))
        .is_some_and(|rest| rest.starts_with("src/") || rest.starts_with("tests/"))
        && path.ends_with(".rs")
        && root.join(path).is_file()
}

/// How far a file named past the first hop is followed, when every path of
/// `changed` is an exact source file of a roster crate, an evaluator source
/// that still exists, or owes the workspace alone: a crate that reads one of
/// the last kind takes every command before this. None for any other path.
fn beyond_first_hop<'a>(
    root: &Path,
    roster: &'a [GateCrate],
    changed: &[String],
) -> Option<source_reads::Beyond<'a>> {
    let mut evaluator = false;
    for path in changed {
        if outside_document(roster, path) {
            return None;
        }
        let (owner, _) = path.split_once('/')?;
        if roster.iter().any(|c| c.name == owner) {
            if !exact_source(root, owner, path) {
                return None;
            }
        } else if evaluator_source(path) {
            if !path.ends_with(".rs") || !regular_source(root, path) {
                return None;
            }
            evaluator = true;
        } else if !(workspace_only_change(path) || crate::allocation_guard::is_record(path)) {
            return None;
        }
    }
    Some(source_reads::Beyond { roster, evaluator })
}

/// The first hop from changed source files (`exact_source`) reaches only
/// the consumers those files reach. A consumer that links an affected
/// crate, runs its tool or finds its files at run time sees its whole
/// output, at any distance. One that only compiles in or embeds named
/// files sees those files: past the first hop it is affected when they,
/// followed through every crate, reach a changed one.
fn close_over_changed_readers(
    root: &Path,
    roster: &[GateCrate],
    selected: &mut Vec<String>,
    readers: &[(String, Vec<String>)],
    inputs: &mut Consumers,
    changed: &[String],
) -> Result<(), String> {
    // A path outside the crates may have selected any of them, for more
    // than the crate's own changed files.
    let own = changed.iter().all(|p| {
        p.split_once('/')
            .is_some_and(|(owner, _)| roster.iter().any(|c| c.name == owner))
            || crate::allocation_guard::is_record(p)
            || (workspace_only_change(p) && !evaluator_source(p) && !outside_document(roster, p))
    });
    let mut pending: Vec<(String, bool)> = selected.iter().map(|s| (s.clone(), own)).collect();
    let mut full = Vec::new();
    let beyond = beyond_first_hop(root, roster, changed);
    while let Some((donor, precise)) = pending.pop() {
        if full.contains(&donor) {
            continue;
        }
        let prefix = format!("{donor}/");
        let paths: Vec<String> = changed
            .iter()
            .filter(|p| p.starts_with(&prefix))
            .cloned()
            .collect();
        let precise =
            precise && !paths.is_empty() && paths.iter().all(|p| exact_source(root, &donor, p));
        if !precise {
            full.push(donor.clone());
        }
        let scope = match (precise, &beyond) {
            (true, _) => Some((paths.as_slice(), None)),
            (false, Some(beyond)) => Some((changed, Some(beyond))),
            (false, None) => None,
        };
        for (_, consumers) in readers.iter().filter(|(name, _)| name == &donor) {
            for consumer in consumers {
                let Some(reader) = roster.iter().find(|c| c.name == *consumer) else {
                    return Err(format!("reader {consumer} is outside the crate roster"));
                };
                // Owed in full already, and so are its own readers.
                if full.contains(consumer)
                    || pending
                        .iter()
                        .any(|(name, precise)| name == consumer && !precise)
                {
                    continue;
                }
                if mail_client(consumer, &donor) && paths.is_empty() {
                    continue;
                }
                let whole = reader.path_dependencies.contains(&donor)
                    || (reader.native_compositor_tests && donor == "td-compositor")
                    || mail_fixture(consumer, &donor)
                    || mail_client(consumer, &donor);
                if let Some((files, beyond)) = scope.filter(|_| !whole) {
                    if !inputs.contains_key(consumer) {
                        let (text, manifest, complete) =
                            crate_reader_scope_inputs(root, reader, source_reads::Scope::Roster)?;
                        inputs.insert(
                            consumer.clone(),
                            ConsumerInputs {
                                source: source_reads::Source::new(text),
                                manifest,
                                complete,
                            },
                        );
                    }
                    let Some(read) = inputs.get(consumer) else {
                        return Err(format!("missing reader inputs for {consumer}"));
                    };
                    if read.complete
                        && !manifest_names(&read.manifest, &donor)
                        && !source_reads::may_read_changed(
                            root,
                            &read.source,
                            &donor,
                            files,
                            beyond,
                        )?
                    {
                        continue;
                    }
                }
                push_unique(selected, consumer);
                pending.push((consumer.clone(), false));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
/// Close `selected` over the reader graph: a crate pushed here is itself
/// looked up in turn, since a reader of a reader saw the change too.
fn close_over_readers(selected: &mut Vec<String>, readers: &[(String, Vec<String>)]) {
    let mut i = 0;
    while let Some(name) = selected.get(i).cloned() {
        for (read, its_readers) in readers {
            if *read == name {
                for reader in its_readers {
                    push_unique(selected, reader);
                }
            }
        }
        i = i.saturating_add(1);
    }
}

/// The recipe-checks scope of a change confined to roster crates and recipe
/// sources (`recipes/`): its changed paths, sorted, when the targets run
/// the recipe-checks gate at all; None otherwise, which runs every check.
/// The cargo narrowing's confinement without its reader closure: the
/// evaluator turns the scope into checks from its own tables of what each
/// recipe stages and which recipes read each recipe source, and a recipe
/// whose crate reads another builds only if it stages that one too, so the
/// table already follows every read a recipe build makes. A `recipes/`
/// path the evaluator cannot place (shared recipe code, the evaluator) is
/// its miss, which lists every check. Paths rather than crates, because a
/// few single files are compiled into every recipe and the rest of their
/// crates are not. Directories stand in for the paths where a path holds
/// whitespace, which the space-separated variable cannot carry, or the
/// list would outgrow `SCOPE_PATHS_MAX`: a crate covers every path under
/// it, and `recipes` alone is a miss.
fn check_scope(root: &Path, changed: &[String], targets: &[String]) -> Option<Vec<String>> {
    // No recipe step reads the debt inventory; as a builder path it would
    // otherwise leave the run unscoped.
    let changed: Vec<String> = changed
        .iter()
        .filter(|p| !crate::allocation_guard::is_record(p))
        .cloned()
        .collect();
    if !runs_recipe_checks(targets)
        || changed.is_empty()
        || changed.iter().any(|p| p.contains(".."))
    {
        return None;
    }
    let roster = discover_gate_crates(root).ok()?;
    let (sources, rest): (Vec<&String>, Vec<&String>) =
        changed.iter().partition(|p| p.starts_with(RECIPE_SOURCES));
    let rest: Vec<String> = rest.into_iter().cloned().collect();
    // The builder and engine run every recipe check, so either leaves the run
    // unscoped, though its crate legs may narrow to the workspace.
    // The host login reader cannot stand in for net in a target scope.
    if rest
        .iter()
        .any(|p| p.starts_with("builder/") || p.starts_with("engine/") || p.starts_with("net/"))
        || rest.iter().any(|p| outside_document(&roster, p))
    {
        return None;
    }
    let mut crates = if rest.is_empty() {
        Vec::new()
    } else {
        changed_roster_crates(&roster, &rest)?
    };
    if !sources.is_empty() {
        crates.push(RECIPE_SOURCES.trim_end_matches('/').to_string());
    }
    let mut paths = changed;
    paths.sort();
    paths.dedup();
    let size = paths
        .iter()
        .map(|p| p.len().saturating_add(1))
        .sum::<usize>();
    if size <= SCOPE_PATHS_MAX && !paths.iter().any(|p| p.contains(char::is_whitespace)) {
        return Some(paths);
    }
    crates.sort();
    crates.dedup();
    Some(crates)
}

/// Whether `targets` run the recipe-checks gate: named, or in `check`.
fn runs_recipe_checks(targets: &[String]) -> bool {
    targets.iter().any(|t| t == "check" || t == "recipe-checks")
}

/// Where the recipe sources live, which the evaluator maps to the checks
/// they reach by recipe rather than by crate.
const RECIPE_SOURCES: &str = "recipes/";

/// The most bytes of changed paths the recipe-checks scope carries before
/// it falls back to crate names: well inside one argument's and one
/// environment string's kernel limit (128 KiB each), which the scope
/// travels as both.
const SCOPE_PATHS_MAX: usize = 32 * 1024;

/// Command text is the execution and journal format. Policy follows the
/// roster entry that produced it, regardless of quoting or flag spelling.
#[derive(Debug, PartialEq, Eq, Copy, Clone)]
enum CargoAction {
    Format,
    Test { suffix: Option<usize> },
    ExtraTest { suffix: usize },
    Clippy,
    Native,
    NoStd,
}

#[derive(Debug, PartialEq, Eq)]
struct CargoLeg {
    name: Option<String>,
    action: CargoAction,
    line: String,
}

impl CargoLeg {
    fn workspace(action: CargoAction, line: String) -> Self {
        Self {
            name: None,
            action,
            line,
        }
    }

    fn member(
        admission: &allocation::Alloc,
        name: &str,
        action: CargoAction,
        line: String,
    ) -> Result<Self, String> {
        let name = allocation::string_in(admission, name).map_err(|_| String::new())?;
        Ok(Self {
            name: Some(name),
            action,
            line,
        })
    }

    fn member_name(&self) -> Option<&str> {
        self.name.as_deref()
    }

    fn is_test(&self) -> bool {
        matches!(
            self.action,
            CargoAction::Test { .. } | CargoAction::ExtraTest { .. }
        )
    }

    fn crypto(&self) -> bool {
        (self.is_test() || self.action == CargoAction::Clippy)
            && self
                .member_name()
                .is_some_and(crate::crypto_policy::admitted)
    }

    fn test_suffix(&self) -> Option<&str> {
        match self.action {
            CargoAction::Test { suffix: Some(at) } | CargoAction::ExtraTest { suffix: at } => {
                self.line.get(at..)
            }
            _ => None,
        }
    }

    /// The group a leg runs in: its crate's, the workspace's (None), the
    /// format check's own, so a drift anywhere fails the preflight without
    /// stopping the workspace suites queued behind it, or the one every
    /// no_std check shares a probe in.
    fn group_key(&self) -> Option<&str> {
        match self.action {
            CargoAction::Format => Some("(format check)"),
            CargoAction::NoStd => Some("(no-std)"),
            _ => self.member_name(),
        }
    }

    /// Whether it runs in a view of its crate. A no-std check compiles, with
    /// tools it shares with the others, only what the crate's test step
    /// compiles in its view.
    fn viewed(&self) -> bool {
        self.name.is_some() && self.action != CargoAction::NoStd
    }

    /// Whether what it prints counts tests.
    fn is_counted(&self) -> bool {
        self.is_test() || self.action == CargoAction::Native
    }

    fn db_test(&self) -> bool {
        self.is_test() && self.member_name() == Some("td-db-server") && !self.crypto()
    }
}

/// What the `cargo-test` preflight runs, in order: the format check, then
/// every `cargo test` before every `cargo clippy`, the workspace before the
/// standalone crates. The format check covers every Rust tree and belongs to
/// no one crate, so it runs with the workspace group on every run, narrowed or
/// not: a repository-wide claim, like the lock guard's. The runner takes the
/// groups side by side, so a drift fails the preflight rather than stopping
/// the other crates' tests.
///
/// Derived from the SAME roster the lock guard reads, so the two can no longer
/// be two hand-written copies of one crate set that drift apart — which is what
/// `every_crate_the_preflight_tests_has_its_lock_guarded` and its reverse were
/// written to catch after `td-install` landed guarded but uncompiled.
fn cargo_test_cmds_all(
    admission: &allocation::Alloc,
    root: &Path,
) -> Result<Vec<CargoLeg>, String> {
    let crates = discover_gate_crates(root)?;
    let mut out = Vec::new();
    let fmt = CargoLeg::workspace(CargoAction::Format, gate_command(admission, false)?);
    allocation::push_in(admission, &mut out, fmt).map_err(|_| String::new())?;
    let tests = allocation::string_in(admission, crate::host_bin::WORKSPACE_TESTS)
        .map_err(|_| String::new())?;
    let workspace = CargoLeg::workspace(CargoAction::Test { suffix: None }, tests);
    allocation::push_in(admission, &mut out, workspace).map_err(|_| String::new())?;
    for k in &crates {
        let mut cmd = crate_test_command(k)?;
        let suffix = if let Some(args) = &k.test_args {
            allocation::push_str_in(admission, &mut cmd, " -- ").map_err(|_| String::new())?;
            let at = cmd.len();
            allocation::push_str_in(admission, &mut cmd, args).map_err(|_| String::new())?;
            Some(at)
        } else {
            None
        };
        if let Some(args) = &k.gate_test_args {
            let mut extra = crate_test_command(k)?;
            allocation::push_str_in(admission, &mut extra, " ").map_err(|_| String::new())?;
            let at = extra.len();
            allocation::push_str_in(admission, &mut extra, args).map_err(|_| String::new())?;
            if extra != cmd {
                let leg = CargoLeg::member(
                    admission,
                    &k.name,
                    CargoAction::ExtraTest { suffix: at },
                    extra,
                )?;
                allocation::push_in(admission, &mut out, leg).map_err(|_| String::new())?;
            }
        }
        allocation::push_in(
            admission,
            &mut out,
            CargoLeg::member(admission, &k.name, CargoAction::Test { suffix }, cmd)?,
        )
        .map_err(|_| String::new())?;
        if k.native_compositor_tests {
            allocation::push_in(
                admission,
                &mut out,
                CargoLeg::member(
                    admission,
                    &k.name,
                    CargoAction::Native,
                    native_compositor_command(k)?,
                )?,
            )
            .map_err(|_| String::new())?;
        }
        add_no_std_command(admission, root, &k.name, &mut out)?;
    }
    add_clippy_cmds(admission, &crates, &mut out)?;
    Ok(out)
}

/// What the non-crypto clippy legs append: rustc's `unused` group (dead
/// code, unused imports, variables, `mut`, `#[must_use]` results,
/// unreachable code) is an error in the checks though an ordinary build only
/// warns. Clippy's own warn-level lints are not raised with it; their set
/// moves with each toolchain.
const CLIPPY_LINT_ARGS: &str = "-- -D unused";

/// The clippy legs, workspace first. The admitted crypto
/// crates go through `crypto-cargo`, which denies every warning itself.
fn add_clippy_cmds(
    admission: &allocation::Alloc,
    crates: &[GateCrate],
    out: &mut Vec<CargoLeg>,
) -> Result<(), String> {
    let line = allocation::format_in(
        admission,
        format_args!("cargo clippy --frozen --workspace {CLIPPY_LINT_ARGS}"),
    )
    .map_err(|_| String::new())?;
    allocation::push_in(
        admission,
        out,
        CargoLeg::workspace(CargoAction::Clippy, line),
    )
    .map_err(|_| String::new())?;
    for k in crates {
        let mut cmd = crate_cargo_command(k, "clippy")?;
        if !crate::crypto_policy::admitted(&k.name) {
            if k.clippy_all_targets {
                allocation::push_str_in(admission, &mut cmd, " --all-targets")
                    .map_err(|_| String::new())?;
            }
            allocation::push_str_in(admission, &mut cmd, " ").map_err(|_| String::new())?;
            allocation::push_str_in(admission, &mut cmd, CLIPPY_LINT_ARGS)
                .map_err(|_| String::new())?;
        }
        allocation::push_in(
            admission,
            out,
            CargoLeg::member(admission, &k.name, CargoAction::Clippy, cmd)?,
        )
        .map_err(|_| String::new())?;
    }
    Ok(())
}

/// Every tree whose Rust the format check covers, relative to the repository,
/// with the edition its manifest declares: the workspace members, every
/// roster crate, and td-net, which is neither.
fn format_roots(root: &Path) -> Result<Vec<(String, String)>, String> {
    let mut dirs = workspace_members(root)?;
    dirs.extend(discover_gate_crates(root)?.into_iter().map(|k| k.name));
    dirs.push("net".to_string());
    dirs.into_iter()
        .map(|dir| {
            let manifest = root.join(&dir).join("Cargo.toml");
            let text = std::fs::read_to_string(&manifest)
                .map_err(|e| format!("{} could not be read: {e}", manifest.display()))?;
            let edition =
                manifest_edition(&text).map_err(|e| format!("{}: {e}", manifest.display()))?;
            Ok((dir, edition))
        })
        .collect()
}

/// The `edition` a manifest's `[package]` table declares, which rustfmt must
/// be told. An inherited edition is refused rather than guessed.
fn manifest_edition(manifest: &str) -> Result<String, String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.split('#').next().unwrap_or_default().trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        let Some(rest) = line.strip_prefix("edition").filter(|_| in_package) else {
            continue;
        };
        let rest = rest.trim_start();
        if rest.starts_with('.') {
            return Err("inherits its edition, which the format check does not resolve".into());
        }
        let Some(value) = rest.strip_prefix('=') else {
            continue;
        };
        let value = value.trim().trim_matches(|c| c == '"' || c == '\'');
        if value.len() != 4 || !value.chars().all(|c| c.is_ascii_digit()) {
            return Err(format!("edition {value:?} is not a year"));
        }
        return Ok(value.to_string());
    }
    Err("declares no edition in [package]".to_string())
}

/// The Rust files git tracks, relative to the repository. Tracked rather than
/// walked: build output, tool caches, the worktrees under `.claude` and editor
/// scratch are not the source, and a hidden directory that is gets checked
/// like any other.
fn tracked_rust_files(root: &Path) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .args(["ls-files", "-z", "--", "*.rs"])
        .current_dir(root)
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "git ls-files: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8(out.stdout)
        .map_err(|_| "git ls-files: a Rust path is not UTF-8".to_string())?;
    Ok(text
        .split('\0')
        .filter(|path| !path.is_empty())
        .map(str::to_string)
        .collect())
}

/// `files` under the format root holding each, as (root, edition, files). A
/// file no root holds is refused by name: that is how a new tree of Rust
/// reds rather than goes unchecked.
fn group_by_root(
    files: &[String],
    roots: &[(String, String)],
) -> Result<Vec<(String, String, Vec<String>)>, String> {
    let mut groups: Vec<(String, String, Vec<String>)> = roots
        .iter()
        .map(|(dir, edition)| (dir.clone(), edition.clone(), Vec::new()))
        .collect();
    for file in files {
        // The separator matters: `td-shell/x.rs` is not in `td-sh`.
        let holder = groups.iter_mut().find(|(dir, _, _)| {
            file.starts_with(dir.as_str()) && file.as_bytes().get(dir.len()) == Some(&b'/')
        });
        match holder {
            Some((_, _, list)) => list.push(file.clone()),
            None => {
                return Err(format!(
                    "{file} is outside every format root (the workspace members, the td-* \
                     crates and net); add its tree to format_roots"
                ))
            }
        }
    }
    Ok(groups)
}

/// rustfmt over every tracked Rust file, not `cargo fmt`: cargo fmt formats
/// the module tree it finds from each target, and the files that compile only
/// through build.rs-generated `include!`/`#[path]` modules (the recipes, the
/// gate definitions) are outside it. `write` formats instead of checking.
/// A check runs the roots beside each other, as many at once as
/// `format_width` says. `--write` runs them one at a time: rustfmt also
/// rewrites the `#[path]` modules a root reaches, several roots reach the
/// same shared file (td-fs's temp_dir.rs among them), and its rewrite is a
/// truncate and write another rustfmt could read half done.
fn check_format(root: &Path, write: bool) -> Result<(), String> {
    let mut groups = group_by_root(&tracked_rust_files(root)?, &format_roots(root)?)?;
    for (_, _, files) in &mut groups {
        // A tracked file deleted from the working tree has nothing to check.
        files.retain(|file| root.join(file).is_file());
    }
    groups.retain(|(_, _, files)| !files.is_empty());
    let width = if write { 1 } else { format_width(groups.len()) };
    rustfmt_roots(root, &groups, write, width)
}

/// rustfmt over each (root, edition, files) group, `width` at a time with
/// the calling thread among them, each group's output printed whole and in
/// group order. The error is the first failure to run rustfmt, in group
/// order, or else names every root rustfmt reported, in that order.
fn rustfmt_roots(
    root: &Path,
    groups: &[(String, String, Vec<String>)],
    write: bool,
    width: usize,
) -> Result<(), String> {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Condvar, Mutex, PoisonError};
    // Whose turn it is to print, the roots that drifted and the first
    // failure to run rustfmt, all in group order.
    struct Report<'a> {
        turn: usize,
        drifted: Vec<&'a str>,
        failed: Option<std::io::Error>,
    }
    let next = AtomicUsize::new(0);
    let report = Mutex::new(Report {
        turn: 0,
        drifted: Vec::new(),
        failed: None,
    });
    let printed = Condvar::new();
    // Groups are claimed in order, so the group whose turn it is has been
    // claimed by a worker that is not waiting: no worker waits forever.
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some((dir, edition, files)) = groups.get(i) else {
            return;
        };
        let mut rustfmt = Command::new("rustfmt");
        rustfmt.args(["--edition", edition.as_str()]);
        if !write {
            rustfmt.arg("--check");
        }
        let got = rustfmt
            .args(files)
            .current_dir(root)
            .stdin(Stdio::null())
            .output();
        let mut held = report.lock().unwrap_or_else(PoisonError::into_inner);
        while held.turn != i {
            held = printed.wait(held).unwrap_or_else(PoisonError::into_inner);
        }
        match got {
            Ok(out) => {
                let _ = std::io::stdout().write_all(&out.stdout);
                let _ = std::io::stderr().write_all(&out.stderr);
                if !out.status.success() {
                    held.drifted.push(dir.as_str());
                }
            }
            Err(e) => {
                if held.failed.is_none() {
                    held.failed = Some(e);
                }
            }
        }
        held.turn = i.saturating_add(1);
        printed.notify_all();
    };
    std::thread::scope(|scope| {
        // A thread the system refuses is one fewer worker; this one works
        // the queue too, so the run finishes on however many it has.
        for _ in 1..width {
            if std::thread::Builder::new()
                .spawn_scoped(scope, work)
                .is_err()
            {
                break;
            }
        }
        work();
    });
    let report = report.into_inner().unwrap_or_else(PoisonError::into_inner);
    if let Some(e) = report.failed {
        return Err(if e.kind() == std::io::ErrorKind::NotFound {
            "the format check requires rustfmt on PATH".to_string()
        } else {
            format!("rustfmt: {e}")
        });
    }
    match (report.drifted.is_empty(), write) {
        (true, _) => Ok(()),
        (false, true) => Err(format!("rustfmt failed in {}", report.drifted.join(", "))),
        (false, false) => Err(format!(
            "not rustfmt-formatted: {}; `td-builder gate-crates fmt --all --write` formats them",
            report.drifted.join(", ")
        )),
    }
}

/// How many rustfmt processes the format check runs at once: the caller's
/// `CARGO_BUILD_JOBS` when it set one, as a hosted run's cargo groups do,
/// the CPUs otherwise; at least one and never more than there are roots.
fn format_width(roots: usize) -> usize {
    let cpus = std::thread::available_parallelism().map_or(1, |n| n.get());
    let jobs = std::env::var("CARGO_BUILD_JOBS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|j| *j > 0)
        .unwrap_or(cpus);
    jobs.min(roots).max(1)
}

fn crate_cargo_command(krate: &GateCrate, action: &str) -> Result<String, String> {
    if crate::crypto_policy::admitted(&krate.name) {
        let binary = std::env::current_exe().map_err(|e| format!("gate executable: {e}"))?;
        let quoted = shell_quote(&binary).ok_or("gate executable path cannot be shell-quoted")?;
        Ok(format!(
            "{quoted} gate-crates crypto-cargo {action} --manifest-path {}/Cargo.toml",
            krate.name
        ))
    } else {
        Ok(format!(
            "cargo {action} --frozen --manifest-path {}/Cargo.toml{}",
            krate.name,
            match (krate.name.as_str(), action) {
                // Its Wycheproof sets run some 40 times slower unoptimised.
                // Here and not in its manifest, which `crypto_policy` pins.
                // `dev`'s debug and overflow assertions stay on.
                ("td-primitives", "test") => " --config profile.test.opt-level=2",
                _ => "",
            }
        ))
    }
}

fn crate_test_command(krate: &GateCrate) -> Result<String, String> {
    let mut cmd = crate_cargo_command(krate, "test")?;
    if let Some(mode) = krate.trusted_test_root {
        cmd.push_str(match mode {
            "shell" => " --config 'env.TD_TEST_TRUSTED_ROOT.value=\"shell\"' --config 'env.TD_TEST_TRUSTED_ROOT.force=true'",
            "private" => " --config 'env.TD_TEST_TRUSTED_ROOT.value=\"private\"' --config 'env.TD_TEST_TRUSTED_ROOT.force=true'",
            _ => " --config 'env.TD_TEST_TRUSTED_ROOT.value=\"1\"' --config 'env.TD_TEST_TRUSTED_ROOT.force=true'",
        });
    }
    Ok(cmd)
}

fn native_compositor_command(krate: &GateCrate) -> Result<String, String> {
    let binary = std::env::current_exe().map_err(|e| format!("gate executable: {e}"))?;
    let quoted = shell_quote(&binary).ok_or("gate executable path cannot be shell-quoted")?;
    // Attribute the tool preparation to its consumer, preserving narrowed gates.
    Ok(format!(
        "{quoted} gate-crates native-compositor --manifest-path {}/Cargo.toml",
        krate.name
    ))
}

fn add_no_std_command(
    admission: &allocation::Alloc,
    root: &Path,
    name: &str,
    commands: &mut Vec<CargoLeg>,
) -> Result<(), String> {
    if no_std::declares(admission, root, name)? {
        let binary = gate_executable(admission)?;
        let path = command_path(admission, &binary)?;
        let cmd = allocation::format_in(
            admission,
            format_args!("'{path}' no-std --manifest-path {name}/Cargo.toml"),
        )
        .map_err(|_| String::new())?;
        let leg = CargoLeg::member(admission, name, CargoAction::NoStd, cmd)?;
        allocation::push_in(admission, commands, leg).map_err(|_| String::new())?;
    }
    Ok(())
}

/// Crate names in roster order.
pub(crate) fn gate_crate_names(root: &Path) -> Result<Vec<String>, String> {
    Ok(discover_gate_crates(root)?
        .into_iter()
        .map(|k| k.name)
        .collect())
}

/// `beside` is what check targets running beside this preflight take
/// (`run_cargo_groups`).
pub(crate) fn run_preflight(
    admission: &allocation::Alloc,
    root: &Path,
    name: &str,
    changed: &[String],
    beside: Beside<'_>,
) -> i32 {
    if matches!(name, "cargo-test" | "net-test") {
        if let Err(e) = crate::allocation_guard::check(root) {
            eprintln!("affected-checks: {e}");
            return 1;
        }
    }

    match name {
        "shell-syntax" => run_shell(root, SHELL_SYNTAX),
        "start-bootstrap" => run_shell(root, "sh tests/start.sh"),
        "host-run-entry" => run_shell(root, "sh tests/host-run.sh"),
        "heal-revert" => run_shell(root, "sh tests/heal-revert.sh"),
        "cargo-test" => {
            // Every lock is checked even for a narrowed command list.
            let locks = match dependency_free_locks(root) {
                Ok(locks) => locks,
                Err(e) => {
                    eprintln!("affected-checks: {e}");
                    return 1;
                }
            };
            for (lock, members) in locks {
                if let Err(e) = assert_dependency_free(root, &lock, &members) {
                    eprintln!("affected-checks: {e}");
                    return 1;
                }
            }
            let commands = if changed.is_empty() {
                cargo_test_cmds_all(admission, root)
            } else {
                cargo_test_cmds(admission, None, root, changed)
            };
            let cmds = match commands {
                Ok(cmds) => cmds,
                Err(e) => {
                    eprintln!("affected-checks: {}", error_text(&e));
                    return 1;
                }
            };
            if cmds.iter().any(CargoLeg::crypto) {
                if let Err(e) = crate::check_loop::host_crypto_crates(root) {
                    eprintln!("affected-checks: {e}");
                    return 1;
                }
            }
            run_cargo_groups(admission, root, &cmds, beside)
        }
        "format" | "net-test" => match gate_command(admission, name == "net-test") {
            Ok(cmd) => run_shell(root, &cmd),
            Err(e) => {
                eprintln!("affected-checks: {e}");
                1
            }
        },
        // The dispatcher's own self-test — run IN-PROCESS (the shell oracle is gone,
        // and this binary IS the dispatcher), so no `td-builder` re-resolution.
        "affected-self-test" => {
            let failures = run_self_test(admission, root);
            for f in &failures {
                eprintln!("FAIL: {f}");
            }
            if failures.is_empty() {
                println!("PASS: affected-checks self-test");
                0
            } else {
                eprintln!("affected-checks self-test: {} failure(s)", failures.len());
                1
            }
        }
        // Verify the committed seed/local-source-roster.txt still matches the
        // catalog's `local_source`/`local_source_trees` declarations (re #469
        // local-source-roster split). Cheap by construction: a pure catalog
        // walk, no fetch, no ladder, no NAR hash — unlike the fetched pins'
        // `seed-digests` (whole universe, warm cache required), this can be a
        // preflight. It reds naming the stale key/row; regenerate with
        // `td-recipe-eval local-source-roster > seed/local-source-roster.txt`.
        "local-source-roster" => run_shell(
            root,
            "cargo run --release --frozen --quiet --manifest-path recipes/Cargo.toml \
             --bin td-recipe-eval -- local-source-roster --check",
        ),
        _ => 0,
    }
}

pub fn main(args: &[String]) -> ExitCode {
    ExitCode::from(run(args))
}

/// The standalone dispatcher returns its check status as an exit code.
pub fn run(args: &[String]) -> u8 {
    match run_selected(&resolve_root(), args, false) {
        RunOutcome::Complete(code) => code,
        RunOutcome::NeedsHost => {
            eprintln!("affected-checks: unexpected deferred execution");
            1
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum RunOutcome {
    Complete(u8),
    NeedsHost,
}

/// With deferral enabled, leave nonempty execution to the shared check host.
/// Empty selections and query failures finish locally with their real status.
pub(crate) fn run_selected(root: &Path, args: &[String], defer_checks: bool) -> RunOutcome {
    let admission = &allocation::Alloc::UNLIMITED;
    let mut base = "origin/main".to_string();
    let mut run = false;
    let mut committed_only = false;
    let mut all_paths = false;
    let mut self_test = false;
    let mut explicit_paths: Vec<String> = Vec::new();

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run" => run = true,
            "--self-test" => self_test = true,
            "--committed-only" => committed_only = true,
            "--all" => all_paths = true,
            "--base" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("affected-checks: --base needs a ref");
                    return RunOutcome::Complete(2);
                }
                base = args[i].clone();
            }
            "--path" => {
                i += 1;
                if i >= args.len() {
                    eprintln!("affected-checks: --path needs a path");
                    return RunOutcome::Complete(2);
                }
                explicit_paths.push(args[i].clone());
            }
            "-h" | "--help" => {
                print!("{HELP}");
                return RunOutcome::Complete(0);
            }
            other => {
                eprintln!("affected-checks: unknown arg '{other}'");
                eprint!("{HELP}");
                return RunOutcome::Complete(2);
            }
        }
        i += 1;
    }

    if self_test {
        let failures = run_self_test(admission, root);
        for f in &failures {
            eprintln!("FAIL: {f}");
        }
        if failures.is_empty() {
            println!("PASS: affected-checks self-test");
            return RunOutcome::Complete(0);
        }
        eprintln!("affected-checks self-test: {} failure(s)", failures.len());
        return RunOutcome::Complete(1);
    }

    use crate::check_timing::{start, Phase};
    let selection = start(Phase::Selection);
    // --- assemble the changed-path set ---
    let explicit = !explicit_paths.is_empty();
    let mut merge_base = String::new();
    let changed: Vec<String> = if explicit {
        sort_unique(explicit_paths.clone())
    } else {
        if !git_ok(
            root,
            &["rev-parse", "--verify", &format!("{base}^{{commit}}")],
        ) {
            if base == "origin/main" && git_ok(root, &["rev-parse", "--verify", "main^{commit}"]) {
                base = "main".to_string();
            } else {
                eprintln!("affected-checks: base ref '{base}' is not available");
                return RunOutcome::Complete(2);
            }
        }
        // The shell's `merge_base=$(git merge-base …)` runs under `set -e`, so a
        // merge-base failure (no common ancestor / shallow clone) aborts non-zero;
        // mirror that rather than continue with an empty merge-base + bogus header.
        match Command::new("git")
            .args(["merge-base", &base, "HEAD"])
            .current_dir(root)
            .output()
        {
            Ok(o) if o.status.success() => {
                merge_base = String::from_utf8_lossy(&o.stdout)
                    .lines()
                    .next()
                    .unwrap_or("")
                    .to_string();
            }
            Ok(o) => {
                eprint!("{}", String::from_utf8_lossy(&o.stderr));
                return RunOutcome::Complete(o.status.code().unwrap_or(1) as u8);
            }
            Err(e) => {
                eprintln!("affected-checks: git merge-base failed: {e}");
                return RunOutcome::Complete(1);
            }
        }
        // EVERY changed-path query is checked: an empty answer from a FAILED
        // diff would be "no changed paths" a few lines below, which exits 0
        // having run nothing — the same fail-open `ready` refuses on its own
        // queries.
        //
        // `--no-renames` because `--name-only` reports only the DESTINATION of
        // a detected rename, and the selection is a function of the paths it is
        // given: `git mv builder/src/x.rs td-review/src/x.rs` would arrive as a
        // td-review path alone, hiding the deletion that can red the workspace.
        // Off, a rename is a delete plus an add and both sides are seen.
        let Some(mut all) = git_lines_checked(
            root,
            &["diff", "--no-renames", "--name-only", &merge_base, "HEAD"],
        ) else {
            eprintln!(
                "affected-checks: git diff --no-renames --name-only {merge_base} HEAD failed"
            );
            return RunOutcome::Complete(1);
        };
        // Checked for the same reason the committed query is, and the
        // narrowing below is why it can no longer be left: a swallowed
        // failure here used to mis-size the check TARGETS, and now also
        // hides the dirty `builder/` path that is the difference between
        // two cargo commands and twenty-eight.
        let dirty: &[&[&str]] = match committed_only {
            true => &[],
            false => &[
                &["diff", "--no-renames", "--name-only"],
                &["diff", "--cached", "--no-renames", "--name-only"],
                &["ls-files", "--others", "--exclude-standard"],
            ],
        };
        let tracked: &[&[&str]] = match all_paths {
            true => &[&["ls-files"]],
            false => &[],
        };
        for q in dirty.iter().chain(tracked) {
            let Some(lines) = git_lines_checked(root, q) else {
                eprintln!("affected-checks: git {} failed", q.join(" "));
                return RunOutcome::Complete(1);
            };
            all.extend(lines);
        }
        sort_unique(all)
    };

    if changed.is_empty() {
        println!("affected-checks: no changed paths relative to {base}");
        return RunOutcome::Complete(0);
    }

    let sel = compute_selection(root, &changed);
    let header = Header {
        all: all_paths && !explicit,
        explicit,
        base: &base,
        merge_base: &merge_base,
    };
    print!(
        "{}",
        format_output(admission, None, root, &header, &changed, &sel, run)
    );

    if !run {
        return RunOutcome::Complete(0);
    }

    if defer_checks && (!sel.preflights.is_empty() || !sel.targets.is_empty()) {
        return RunOutcome::NeedsHost;
    }

    drop(selection);
    // --- execute ---
    // Hosted, the targets run beside the preflights when the pool lends the
    // preflights a twin of the request's grant (`overlap`). Neither phase
    // cancels the other; a red preflight decides the exit code.
    if !sel.preflights.is_empty()
        && !sel.targets.is_empty()
        && crate::check_memory::request_job_budget().is_some()
    {
        if let Some(mut cmd) = self_check_command(root, &sel, &changed) {
            let ready = if check_runs_cargo(&cmd, &sel.targets) {
                Err("the check runs the Cargo preflight itself")
            } else {
                overlap::output().and_then(|output| Ok((output, overlap::lend()?)))
            };
            let why = match ready {
                Ok((output, lent)) => {
                    let span = start(Phase::Targets);
                    let started = std::time::Instant::now();
                    let shared = shared_jobs::SharedJobs::new(admission).ok();
                    let ended = std::sync::atomic::AtomicBool::new(false);
                    let lanes = Beside {
                        jobs: lent.jobs,
                        shared: shared.as_ref(),
                        ended: Some(&ended),
                        compare: header.all,
                    };
                    // The targets' grant stays with this request, so its
                    // jobs go to the lanes still compiling.
                    let done = || {
                        ended.store(true, std::sync::atomic::Ordering::Release);
                        if let Some(shared) = lanes.shared {
                            shared.add(lanes.jobs);
                        }
                    };
                    let beside = overlap::beside(&mut cmd, output, &done, || {
                        let failed = run_preflights(admission, root, &sel, &changed, lanes);
                        drop(lent);
                        failed
                    });
                    if beside.is_ok() {
                        record_span(
                            root,
                            crate::forge_manifest::Kind::Phase,
                            "targets-beside-preflights",
                            crate::forge_manifest::Answer::None,
                            started,
                        );
                    }
                    match beside {
                        Ok((Some((pre, failed)), code)) => {
                            drop(span);
                            println!(
                                "affected-checks: preflight {pre} exited {failed}; the check \
                                 targets beside it exited {code}"
                            );
                            return RunOutcome::Complete(failed as u8);
                        }
                        Ok((None, code)) => {
                            drop(span);
                            return RunOutcome::Complete(targets_outcome(&sel, code));
                        }
                        // Nothing ran: the span records nothing.
                        Err(why) => {
                            std::mem::forget(span);
                            why
                        }
                    }
                }
                Err(why) => why,
            };
            println!("affected-checks: check targets run after the preflights: {why}");
        }
    }
    let alone = Beside {
        compare: header.all,
        ..Default::default()
    };
    if let Some((_, code)) = run_preflights(admission, root, &sel, &changed, alone) {
        return RunOutcome::Complete(code as u8);
    }

    // Nothing escalates to the full loop: every diff runs its bounded selected
    // targets.
    if !sel.targets.is_empty() {
        let _span = start(Phase::Targets);
        let started = std::time::Instant::now();
        let code = run_self_check(root, &sel, &changed);
        record_span(
            root,
            crate::forge_manifest::Kind::Phase,
            "targets",
            crate::forge_manifest::Answer::None,
            started,
        );
        return RunOutcome::Complete(targets_outcome(&sel, code));
    }

    RunOutcome::Complete(0)
}

/// The preflights in order, to the first that fails: its name and code.
fn run_preflights<'a>(
    admission: &allocation::Alloc,
    root: &Path,
    sel: &'a Selection,
    changed: &[String],
    beside: Beside<'_>,
) -> Option<(&'a str, i32)> {
    use crate::check_timing::{start, Phase};
    for pre in sel.preflight_steps() {
        let _span = start(Phase::Preflight);
        let started = std::time::Instant::now();
        let code = run_preflight(admission, root, pre, changed, beside);
        record_span(
            root,
            crate::forge_manifest::Kind::Preflight,
            pre,
            match code {
                0 => crate::forge_manifest::Answer::Pass,
                _ => crate::forge_manifest::Answer::Fail,
            },
            started,
        );
        if code != 0 {
            return Some((pre, code));
        }
    }
    None
}

/// A preflight step's or phase's wall time for the forge manifest.
fn record_span(
    root: &Path,
    kind: crate::forge_manifest::Kind,
    name: &str,
    answer: crate::forge_manifest::Answer,
    started: std::time::Instant,
) {
    crate::forge_manifest::record(
        root,
        &crate::forge_manifest::Entry {
            kind,
            name,
            answer,
            key: "-",
            millis: u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX),
            detail: "-",
        },
    );
}

/// The targets' exit code as the run's.
fn targets_outcome(sel: &Selection, code: i32) -> u8 {
    // EXIT_UNPROVISIONED is the loop's documented "nothing could run
    // here" machine signal. It is explained loudly here but PROPAGATED UNCHANGED —
    // never rewritten to success: the run did not validate the targets,
    // and the exit code must say so (PR review); the caller decides what
    // PARTIAL means for its tier. The loop prints its own reason before it
    // exits 69, so this line points at that rather than restating it; the
    // preflights above (cargo test, on the TRUST.md rust-toolchain control
    // plane) are then the per-PR validation.
    if code == crate::check_loop::EXIT_UNPROVISIONED {
        println!(
            "affected-checks: check targets [{}] exited UNPROVISIONED (69) — the loop \
             could not run on this host (its reason is above); the preflights above \
             are the coverage; exit code 69 propagated unchanged",
            sel.targets.join(" ")
        );
    }
    code as u8
}

// ---------------------------------------------------------------------------
// Tests — the durable self-test guard + the removable shell differential oracle.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    /// A `.md` path for each place a rule of this file may name: every
    /// alternative of its patterns, and every prefix.
    fn documents_the_rules_may_name() -> Vec<String> {
        let source = include_str!("affected.rs");
        let rules = source.split("\nmod tests {").next().unwrap();
        // A string goes on after a backslash at the line's end.
        let rules = rules.replace("\\\n", "");
        let mut paths = Vec::new();
        for text in rules.lines().flat_map(|line| line.split('"')) {
            for one in text.split('|') {
                let path = match one.strip_suffix('*') {
                    Some(start) if !start.ends_with('.') => format!("{start}new.md"),
                    _ if one.ends_with('/') => format!("{one}new.md"),
                    _ => one.to_owned(),
                };
                let path = path.replace('*', "new");
                let plain = |b: u8| b.is_ascii_alphanumeric() || b"/._-".contains(&b);
                if path.ends_with(".md") && path.bytes().all(plain) {
                    paths.push(path);
                }
            }
        }
        paths
    }

    /// The forge gives a push of such paths alone to a small slot, which
    /// must never start a build (td-forge/DESIGN.md, "The small slot").
    #[test]
    fn the_forge_calls_unchecked_what_selects_nothing() {
        let root = repo_root();
        let out = Command::new("git")
            .args(["ls-files", "-z"])
            .current_dir(&root)
            .output()
            .unwrap();
        let text = String::from_utf8(out.stdout).unwrap();
        let roster = discover_gate_crates(&root);
        let mut paths = documents_the_rules_may_name();
        for known in [
            "builder/src/new.md",
            "engine/src/new.md",
            "engine/tests/new.md",
            "net/new.md",
            "recipes/new.md",
            "seed/patches/new.md",
            "seed/stage0/new.md",
            "td-profiler/DESIGN.md",
            "td-ui/new.md",
        ] {
            assert!(paths.iter().any(|p| p == known), "{known} is not tried");
        }
        // A new document beside each file there is, and those there are.
        for path in text.split('\0').filter(|p| !p.is_empty()) {
            let beside = Path::new(path).with_file_name("new.md");
            paths.push(beside.to_str().unwrap().to_owned());
            if path.ends_with(".md") || path.ends_with(".gitignore") {
                paths.push(path.to_owned());
            }
        }
        paths.extend(["new.rs", "AGENTS.md.rs"].map(str::to_owned));
        paths.sort();
        paths.dedup();
        let mut seen = [0; 2];
        for path in &paths {
            let selection = select_paths(&root, &roster, [path.as_str()].into_iter());
            let nothing = selection.preflights.is_empty() && selection.targets.is_empty();
            let unchecked = crate::forge_documents::unchecked(path.as_bytes());
            assert!(nothing || !unchecked, "{path} selects checks");
            *seen.get_mut(usize::from(unchecked)).unwrap() += 1;
        }
        assert!(seen.iter().all(|n| *n > 0), "{seen:?}");
    }

    #[test]
    fn forge_mode_takes_no_preflight_pass_from_the_journal() {
        crate::forge_manifest::in_both_modes(
            "affected::tests::forge_mode_takes_no_preflight_pass_from_the_journal",
            |forge| assert_eq!(super::preflight_reuse(), !forge),
        );
    }

    /// Whether a cargo-test command covers more than one crate: the workspace
    /// suites, and the format check, which covers every Rust tree.
    fn is_workspace_cmd(command: &str) -> bool {
        command.contains("--workspace") || is_format_check(command)
    }

    fn cargo_driver(command: &str, driver: &str) -> bool {
        command.starts_with(driver)
            || driver
                .trim()
                .strip_prefix("cargo ")
                .is_some_and(|verb| command.contains(&format!(" gate-crates crypto-cargo {verb} ")))
    }

    use super::*;
    // Parse printed commands independently of the planner for assertions.
    /// Whether a cargo-test command is the format check.
    fn is_format_check(command: &str) -> bool {
        command.ends_with(" gate-crates fmt --all")
    }
    /// The crate a `--manifest-path <crate>/Cargo.toml` command names; None for the
    /// workspace and format checks, which belong to no single crate.
    fn cmd_manifest_crate(cmd: &str) -> Option<&str> {
        // The quoted gate executable path may itself contain this flag's text.
        let args = match cmd.strip_prefix('\'') {
            Some(quoted) => quoted.split_once('\'')?.1,
            None => cmd,
        };
        Some(args.rsplit_once("--manifest-path ")?.1.split_once('/')?.0)
    }

    fn native_command(cmd: &str) -> bool {
        cmd.strip_prefix('\'')
            .and_then(|quoted| quoted.split_once('\''))
            .is_some_and(|(_, args)| {
                args.starts_with(" gate-crates native-compositor --manifest-path ")
            })
    }
    fn crate_tests<'a>(
        cmds: &'a [String],
        krate: &'a str,
    ) -> impl DoubleEndedIterator<Item = &'a String> {
        cmds.iter().filter(move |c| {
            (c.starts_with("cargo test ") || c.contains(" gate-crates crypto-cargo test "))
                && cmd_manifest_crate(c) == Some(krate)
        })
    }

    /// The `--` suffix of `krate`'s own `cargo test` command, if it declared one.
    fn declared_test_args<'a>(cmds: &'a [String], krate: &'a str) -> Option<&'a str> {
        crate_tests(cmds, krate)
            .next_back()?
            .split_once(" -- ")
            .map(|(_, args)| args)
    }
    fn lines(legs: Vec<CargoLeg>) -> Vec<String> {
        legs.into_iter().map(|leg| leg.line).collect()
    }

    pub(super) fn fixture_legs(lines: &[String]) -> Vec<CargoLeg> {
        lines
            .iter()
            .map(|line| CargoLeg {
                name: cmd_manifest_crate(line).map(str::to_string),
                action: if is_format_check(line) {
                    CargoAction::Format
                } else if line.contains(" no-std --manifest-path ") {
                    CargoAction::NoStd
                } else if native_command(line) {
                    CargoAction::Native
                } else if cargo_driver(line, "cargo clippy ") {
                    CargoAction::Clippy
                } else {
                    CargoAction::Test { suffix: None }
                },
                line: line.clone(),
            })
            .collect()
    }

    fn render_cargo_test(cmds: &[CargoLeg]) -> String {
        super::render_cargo_test(&allocation::Alloc::UNLIMITED, cmds).unwrap()
    }

    /// Reader graphs of the checkout under test, which no test changes: each
    /// takes a scan of every crate's source. A call borrows one and puts it
    /// back, so no more are built than calls run at once.
    static READER_GRAPHS: std::sync::Mutex<Vec<ReaderGraphMemo>> =
        std::sync::Mutex::new(Vec::new());

    fn with_reader_graph<T>(root: &Path, run: impl FnOnce(Option<&mut ReaderGraphMemo>) -> T) -> T {
        if root != repo_root() {
            return run(None);
        }
        let kept = READER_GRAPHS.lock().unwrap().pop();
        let mut memo = kept.unwrap_or_default();
        let out = run(Some(&mut memo));
        READER_GRAPHS.lock().unwrap().push(memo);
        out
    }

    fn preflight_cmd(root: &Path, name: &str, changed: &[String]) -> Option<String> {
        with_reader_graph(root, |memo| {
            super::preflight_cmd(&allocation::Alloc::UNLIMITED, memo, root, name, changed)
                .map(|s| s.into_owned())
        })
    }

    fn cargo_test_cmds_all(root: &Path) -> Result<Vec<String>, String> {
        super::cargo_test_cmds_all(&allocation::Alloc::UNLIMITED, root).map(lines)
    }

    fn cargo_test_cmds(root: &Path, changed: &[String]) -> Result<Vec<String>, String> {
        with_reader_graph(root, |memo| {
            super::cargo_test_cmds(&allocation::Alloc::UNLIMITED, memo, root, changed).map(lines)
        })
    }

    fn path_output(root: &Path, path: &str) -> String {
        with_reader_graph(root, |memo| {
            super::path_output(&allocation::Alloc::UNLIMITED, memo, root, path)
        })
    }

    #[test]
    fn ready_defers_every_nonempty_selection_before_execution() {
        let root = repo_root();
        for path in [
            "README.md",
            "LICENSE",
            "LICENSES/Apache-2.0.txt",
            "COPYING",
            "td-vm/DESIGN.md",
            ".gitignore",
            "engine/DESIGN.md",
            "net/DESIGN.md",
            "net/src/DESIGN.md",
            "td-boot/DESIGN.md",
            "td-ui/DESIGN.md",
            "td-compositor/DESIGN.md",
            "td-portal/DESIGN.md",
            "td-secret/DESIGN.md",
            "td-busd/DESIGN.md",
            "td-mail/DESIGN.md",
            "td-news/DESIGN.md",
            "td-install-vm-test/DESIGN.md",
            // A retained document inside a local-source tree used to always
            // select the (now-removed) local-source-digests preflight; that
            // identity is re-derived live (re #469 local-source-roster
            // split), so this now selects nothing, like any other doc.
            "engine/README.md",
        ] {
            let args = vec!["--path".into(), path.into(), "--run".into()];
            assert_eq!(
                run_selected(&root, &args, true),
                RunOutcome::Complete(0),
                "{path}"
            );
        }
        for path in [
            "td-profiler/DESIGN.md",
            "td-review/src/main.rs",
            "unknown.rs",
        ] {
            let args = vec!["--path".into(), path.into(), "--run".into()];
            assert_eq!(
                run_selected(&root, &args, true),
                RunOutcome::NeedsHost,
                "{path}"
            );
        }
        assert_eq!(
            run_selected(&root, &["--base".into()], true),
            RunOutcome::Complete(2)
        );
    }

    /// Targets run beside the preflights only when the check they start
    /// leaves the Cargo preflight to the branch's own.
    #[test]
    fn a_check_that_would_run_cargo_itself_is_not_run_beside_the_preflights() {
        let goals = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let mut cmd = Command::new("td-builder");
        cmd.env("TD_CHECK_DISABLE", "");
        assert!(check_runs_cargo(&cmd, &goals(&["check", "recipe-checks"])));
        assert!(!check_runs_cargo(&cmd, &goals(&["recipe-checks"])));
        cmd.env("TD_CHECK_DISABLE", " cargo-test");
        assert!(!check_runs_cargo(&cmd, &goals(&["check", "recipe-checks"])));
        assert!(check_runs_cargo(&cmd, &goals(&["no-such-goal"])));
    }

    fn repo_root() -> PathBuf {
        // builder/ → repo root.
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .unwrap()
            .to_path_buf()
    }

    /// The fixtures these two tests read, asserted rather than used to SKIP.
    ///
    /// There was one marker for both, and it required `check.sh` — which
    /// 578b4ef5 retired, stranding it. The `cargo test` copy of both tests has
    /// been skipping ever since: an `eprintln!` + `return` inside a `#[test]`
    /// is captured, so it read as green. (The suite itself kept running through
    /// its other two entry points, the `--self-test` verb and the
    /// `affected-self-test` preflight, neither of which consults a marker.)
    ///
    /// Both halves are now hard failures, because the environment the skip
    /// defended does not exist in this tree: it was justified by a package build
    /// whose source is `builder/` alone, and no recipe builds `builder`. A tree
    /// missing these should RED — a test that decides for itself not to run is
    /// the failure mode that produced the stranding above.
    ///
    /// They are separate because the two tests read different things:
    /// `run_self_test` needs `builder/src/gate_defs`, through `gate_files` (its
    /// cargo selections read the roster crates' sources, whatever is there),
    /// while the lock roster reads the SIBLING crates' locks. The lock half is
    /// asked of the roster's own first entry, so a renamed lock moves the check
    /// with it instead of stranding it again.
    fn require_gate_defs(root: &Path) {
        assert!(
            root.join("builder/src/gate_defs").is_dir(),
            "builder/src/gate_defs absent at {} — the self-test's only fixture",
            root.display()
        );
    }

    fn require_sibling_locks(root: &Path) {
        let locks = gate_locks();
        let Some((first, _)) = locks.first() else {
            panic!("the lock roster is empty");
        };
        assert!(
            root.join(first).is_file(),
            "{first} absent at {} — the lock roster's own first entry",
            root.display()
        );
    }

    /// The three derived rosters, resolved against the real tree. Tests may
    /// panic where production code may not (AGENTS.md, 'Rust code'), and a
    /// roster that cannot be read is a broken checkout rather than a finding.
    fn gate_roster() -> Vec<GateCrate> {
        discover_gate_crates(&repo_root()).expect("gate roster")
    }

    fn gate_cmds() -> Vec<String> {
        cargo_test_cmds_all(&repo_root()).expect("cargo command list")
    }

    fn gate_locks() -> Vec<(String, LockMembers)> {
        dependency_free_locks(&repo_root()).expect("lock roster")
    }

    /// Every `.rs` under `dir`, recursively — the recipes crate nests its
    /// modules, so a flat read would miss the file that matters.
    ///
    /// Unwraps rather than skipping an unreadable entry: its caller asserts the
    /// ABSENCE of a string, so a directory silently not walked is a guard that
    /// passes because it looked at nothing.
    fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            // The entry's OWN type, which does not follow a symlink: `is_dir()`
            // on the path would, and a link cycle would recurse until the stack
            // ran out rather than fail. A symlink is REFUSED rather than
            // skipped, since either way of skipping one is this scan looking at
            // less than it reports — a link to a directory would drop a whole
            // subtree, and one to a file would drop the file.
            let ty = e.file_type().unwrap();
            let p = e.path();
            assert!(!ty.is_symlink(), "{p:?}: symlink in a scanned source tree");
            if ty.is_dir() {
                collect_rs_files(&p, out);
            } else if ty.is_file() && p.extension().is_some_and(|x| x == "rs") {
                out.push(p);
            }
        }
    }

    /// The staging scans read CODE, so the comment strip they read through
    /// has to keep code and drop prose — and its dangerous failure is the
    /// silent one, a strip that removes too much and blinds the scan without
    /// failing anything.
    #[test]
    fn the_comment_strip_keeps_code_and_drops_prose() {
        // Prose naming a file is not an include of it.
        assert!(!strip_line_comments("// staged.rs is deliberately absent").contains("staged"));
        assert!(!strip_line_comments("    //! reaches staged").contains("staged"));
        // Code survives, including code with a comment after it — the case a
        // naive "drop any line containing //" would lose.
        assert!(strip_line_comments("mod staged; // the module").contains("mod staged;"));
        assert!(strip_line_comments("let x = 1;\nlet y = 2;").contains("let y = 2;"));
        // And the strip must not join lines: two declarations on separate lines
        // stay on separate lines, or a needle could straddle the seam.
        assert_eq!(strip_line_comments("a // x\nb").lines().count(), 2);
        // A `//` inside a string literal is not a comment. Cutting there would
        // discard the rest of a real line and HIDE what follows from the scan,
        // which is the one direction this must not fail in.
        assert!(
            strip_line_comments(r#"let u = "http://x"; mod staged;"#).contains("mod staged;"),
            "a URL must not swallow the declaration after it"
        );
        // Balanced quotes then a real comment still cuts.
        assert!(!strip_line_comments(r#"let u = "x"; // staged"#).contains("staged"));
        // The evasion a reviewer proposed against the first draft: a DOUBLED
        // SLASH inside a path string. `src//staged.rs` is the same file to
        // Linux, so a stripper that cut there would let the include through.
        assert!(
            strip_line_comments(r#"#[path = "../../engine/src//staged.rs"] mod staged;"#)
                .contains("src//staged.rs"),
            "a doubled slash inside a path string must not hide the include"
        );
    }

    #[test]
    fn glob_basics() {
        assert!(glob_match("builder/src/*", "builder/src/a/b.rs")); // '*' spans '/'
        assert!(glob_match("*.md", "a/b.md"));
        assert!(glob_match("recipes/src/*.rs", "recipes/src/source_pins.rs"));
        assert!(!glob_match(
            "recipes/src/*.rs",
            "recipes/src/source_pins.rsX"
        ));
        assert!(!glob_match("CHEAP_GATES", "CHEAP_GATESX"));
        assert!(pattern_matches("check.sh|builder/src/gates.rs", "check.sh"));
        assert!(!pattern_matches(
            "check.sh|builder/src/gates.rs",
            "check.sh2"
        ));
    }

    #[test]
    fn self_test_targets_match_full_dry_runs() {
        let root = crate::test_temp::TempDir::new("td-self-test-lines").unwrap();
        let probe = root.join("td-probe");
        std::fs::create_dir(&probe).unwrap();
        std::fs::write(
            probe.join("Cargo.toml"),
            "[package]\nname = \"td-probe\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        let roster = discover_gate_crates(&root);
        assert!(roster.is_ok());
        for path in [
            "",
            "td-probe/DESIGN.md",
            "td-probe/src/lib.rs",
            "td-init/src/main.rs",
            "builder/src/main.rs",
            "new/unmapped.file",
        ] {
            let selected = select_paths(&root, &roster, std::iter::once(path));
            let output = path_output(&root, path);
            let line = check_line(&selected.targets).unwrap_or_default();
            assert_eq!(
                last_check_targets(&line),
                last_check_targets(&output),
                "{path}"
            );
            assert_eq!(last_check_targets(&line), selected.targets, "{path}");
            assert_eq!(
                selected.preflights,
                compute_selection(&root, &[path.into()]).preflights,
                "{path}"
            );
        }
    }

    // DURABLE: the dispatcher's own policy, exercised over the real gate_defs +
    // tests tree. Runs on every PR via the required `cargo-test` job. No shell,
    // no Guix — it still holds with no oracle in the room.
    #[test]
    fn self_test_passes_against_repo() {
        let root = repo_root();
        require_gate_defs(&root);
        let failures = run_self_test(&allocation::Alloc::UNLIMITED, &root);
        assert!(failures.is_empty(), "self-test failures: {failures:#?}");
    }

    /// The self-test walks `gate_files` and reds on any entry no gate
    /// registers, so it has to see the same files the GENERATOR does. An
    /// editor dropping is a `.rs` to `extension()` and is skipped by
    /// `builder/build.rs`, which is a real working tree failing a test over a
    /// file that is not a gate.
    #[test]
    fn a_gate_dir_dropping_is_skipped_as_the_generator_skips_it() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-files").unwrap();
        let root = _root_cleanup.join("fixture");
        let defs = root.join("builder/src/gate_defs");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&defs).unwrap();
        // `.#100-real.rs` is the one the dot-skip is for — an emacs lock whose
        // extension IS `rs`. The `.swp` and the `.txt` ride the pre-existing
        // extension filter, and are here so dropping that filter also reds.
        for n in [
            "100-real.rs",
            ".100-real.rs.swp",
            ".#100-real.rs",
            "notes.txt",
        ] {
            std::fs::write(defs.join(n), "").unwrap();
        }
        let got: Vec<String> = gate_files(&root)
            .unwrap()
            .iter()
            .filter_map(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
            .collect();
        std::fs::remove_dir_all(&root).ok();
        assert_eq!(got, vec!["100-real.rs".to_string()]);
        // The MIRROR, pinned against the generator's own source: nothing else
        // ties the two rules together, so a build.rs that later skipped `~`
        // backups too would diverge from this one silently — and the divergence
        // presents as the self-test redding a working tree, which is the
        // failure this test exists for.
        let gen = std::fs::read_to_string(repo_root().join("builder/build.rs")).unwrap();
        assert!(
            gen.contains("name.starts_with('.')"),
            "build.rs no longer skips dot names the way gate_files does"
        );
    }

    /// The reader graph the cargo-test narrowing rests on, checked against
    /// the tree rather than trusted. The `#[path]` and `include_str!` readers
    /// cover both mounted files and native fixtures. Check direct readers,
    /// a leaf crate and the absence of self-edges or off-roster names.
    #[test]
    fn the_reader_graph_carries_every_include_the_tree_has() {
        let root = repo_root();
        // An error, not an empty roster, is what the builder-only package
        // sandbox produces: `discover_gate_crates` refuses an empty one.
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let readers = crate_readers(&root, &roster).expect("crate readers");
        let readers_of = |name: &str| -> Vec<&str> {
            let mut out: Vec<&str> = readers
                .iter()
                .filter(|(read, _)| read == name)
                .flat_map(|(_, its)| its.iter().map(String::as_str))
                .collect();
            out.sort_unstable();
            out
        };
        // authd, jail, login, mixer, seatd and settings name the compositor
        // runtime directory in fixed argv, resolution tests, the render grant
        // test, the recorder socket, seat assignment and the Software launch.
        // The conservative textual edge widens checks even without a read.
        // UI consumers including taskmgr declare native-compositor-tests,
        // a tool edge (not a source read) discovered by the native runner.
        assert_eq!(
            readers_of("td-compositor"),
            [
                "td-agent",
                "td-authd",
                "td-desktop",
                "td-desktop-peer",
                "td-editor",
                "td-jail",
                "td-login",
                "td-mail",
                "td-mixer",
                "td-pass",
                "td-pdf-view",
                "td-photo",
                "td-pinentry",
                "td-portal",
                "td-seatd",
                "td-secret",
                "td-settings",
                "td-setup",
                "td-taskmgr",
                "td-term",
                "td-video",
                "td-vm",
                "td-vm-guest",
                "td-vmm-viewer",
                "td-web",
            ]
        );
        // Jail, login, update and the VM helper share the primary-account reader;
        // td-setup spells td-authd's setup intake path, and td-install's
        // storage worker includes its consent codec. The portal names
        // authd's notebook credential intake path. Settings and taskmgr
        // name its settings intake for time, hostname and signal requests.
        // A td-agent test reads the authd workspace status message.
        assert_eq!(
            readers_of("td-authd"),
            [
                "td-agent",
                "td-compositor",
                "td-firstboot",
                "td-install",
                "td-jail",
                "td-login",
                "td-portal",
                "td-secret",
                "td-settings",
                "td-setup",
                "td-taskmgr",
                "td-update",
                "td-vm-guest"
            ]
        );
        // td-login is here for a test's argument string `/bin/td-busd/`, no
        // read at all: the edge only widens, and pinning it pins the rule that
        // a name is a name wherever it is spelled. td-authd includes the
        // application policy to bind a credential to the ledger's uid,
        // td-web and td-pdf-view the bus client, codec and portal intake for
        // their link and document intakes, and td-infra the client, codec and
        // portal request for its sign-in handoff.
        assert_eq!(
            readers_of("td-busd"),
            [
                "td-audio",
                "td-authd",
                "td-compositor",
                "td-firstboot",
                "td-infra",
                "td-jail",
                "td-login",
                "td-open",
                "td-pdf-view",
                "td-portal",
                "td-secret",
                "td-web"
            ]
        );
        // td-authd compiles td-boot's admission record codec by `#[path]`.
        assert_eq!(
            readers_of("td-boot"),
            [
                "td-authd",
                "td-infra",
                "td-install",
                "td-kexec",
                "td-update"
            ]
        );
        // The interactive terminals and the viewer use the PTY crate, as do
        // the terminal tests of td-init, td-sh and td-util.
        assert_eq!(
            readers_of("td-pty"),
            [
                "td-init",
                "td-mux",
                "td-sandbox",
                "td-sh",
                "td-term",
                "td-util",
                "td-vmm-viewer"
            ]
        );
        // Dev-dependency edges count: a td-source-scan change runs every
        // consumer's confinement tests.
        assert_eq!(
            readers_of("td-source-scan"),
            [
                "td-busd",
                "td-init",
                "td-jail",
                "td-login",
                "td-netd",
                "td-primitives",
                "td-sh",
                "td-ssh",
                "td-svc",
                "td-util"
            ]
        );
        // The three private channel endpoints compile one codec. The
        // wizard obtains the public protocol through td-install.
        assert_eq!(
            readers_of("td-install-consent"),
            ["td-authd", "td-install", "td-install-vm-test"]
        );
        assert_eq!(
            readers_of("td-install-plan"),
            ["td-install", "td-install-vm-test", "td-setup-model"]
        );
        assert_eq!(readers_of("td-install"), ["td-setup"]);
        assert!(readers_of("td-review").is_empty(), "{readers:?}");
        // td-mail and td-news take their document pane from td-ui's editor
        // core; td-agent uses the editor file publisher.
        assert_eq!(readers_of("td-editor"), ["td-agent"]);
        assert_eq!(readers_of("td-editor-model"), ["td-editor"]);
        // Public VM retention-ref and guest workspace paths also spell td-vm/.
        // Authd's fixed task-terminal directory joins the compositor and guest
        // helper as a conservative textual reader of the VM crate.
        assert_eq!(
            readers_of("td-vm"),
            ["td-authd", "td-compositor", "td-vm-guest"]
        );
        // td-mux edits a long line through its redraw.
        assert_eq!(readers_of("td-sh-syntax"), ["td-mux-core", "td-sh"]);
        assert_eq!(readers_of("td-txt-model"), ["td-txt"]);
        assert_eq!(readers_of("td-util-model"), ["td-util"]);
        assert!(readers_of("td-sh").is_empty(), "{readers:?}");
        for (read, its_readers) in &readers {
            assert!(!its_readers.contains(read), "{read} reads itself");
            assert!(
                roster.iter().any(|c| c.name == *read),
                "{read} is not on the roster"
            );
            for reader in its_readers {
                assert!(
                    roster.iter().any(|c| c.name == *reader),
                    "{reader} is off the roster"
                );
            }
        }
    }

    /// No branch change selects the integration tier: main runs it after a
    /// landing. A boot-path change is named in a note and still says the
    /// tier is deferred where the gates run. A boot crate's tests, docs and
    /// ignore file are not named, nor is a crate whose name only starts
    /// like one.
    #[test]
    fn a_boot_path_change_leaves_the_integration_tier_to_main() {
        let root = repo_root();
        let goal = crate::integration::GOAL;
        for path in [
            "td-init/src/main.rs",
            "td-sh/src/lib.rs",
            "td-vmm/src/main.rs",
            "td-desktop-peer/src/clipboard.rs",
            "builder/src/native_tests.rs",
            "td-boot/src/protocol.rs",
            "td-login/src/main.rs",
            "td-svc/src/main.rs",
            "td-svc-model/src/backoff.rs",
            "td-kexec/Cargo.toml",
            "td-install/Cargo.lock",
            "td-install-vm-test/src/main.rs",
            "td-firstboot/src/main.rs",
            "td-protector/src/luks2.rs",
            "td-luks/src/header.rs",
            "td-tpm/src/lib.rs",
            "td-json/Cargo.toml",
            "recipes/src/recipes/td-init.rs",
            "recipes/src/recipes/td-install-vm-test.rs",
            "recipes/src/recipes/linux-x86-64.rs",
            "recipes/src/recipes/linux-x86-64.config",
            "recipes/src/recipes/kernel-probe-initramfs.rs",
            "recipes/src/recipes/system-x86-64.rs",
            "recipes/src/bin/td_recipe_eval/checks/native_boot.rs",
            "recipes/src/bin/td_recipe_eval/checks/native_boot/live.rs",
            "td-nocloud/src/seed.rs",
            "builder/src/integration.rs",
        ] {
            let sel = compute_selection(&root, &[path.to_string()]);
            assert!(
                !sel.targets.iter().any(|t| t == goal),
                "{path}: {:?}",
                sel.targets
            );
            assert!(
                sel.notes.iter().any(|n| n.contains("on the boot path")),
                "{path}"
            );
        }
        for path in [
            "td-init/README.md",
            "td-init/.gitignore",
            "td-sh/spec/README",
            "td-sh/tests/posix.rs",
            "td-bootx/src/main.rs",
            "recipes/src/recipes/td-bootx.rs",
            "td-fs/src/real_file.rs",
            "td-fs/Cargo.toml",
            "recipes/src/recipes/uutils.rs",
            "td-compositor/src/main.rs",
            "builder/src/main.rs",
        ] {
            let sel = compute_selection(&root, &[path.to_string()]);
            assert!(
                !sel.targets.iter().any(|t| t == goal),
                "{path}: {:?}",
                sel.targets
            );
            assert!(
                !sel.notes.iter().any(|n| n.contains("on the boot path")),
                "{path}"
            );
        }
        assert!(path_output(&root, "recipes/src/recipes/uutils.rs").contains("deferred to main"));
        assert!(path_output(&root, "td-init/src/main.rs").contains("deferred to main"));
        assert!(!default_check_covers_target(&root, goal));
    }

    /// The recipe-checks scope follows the cargo narrowing's confinement
    /// without its reader closure: a td-compositor change scopes to its own
    /// changed path, though many crates read td-compositor; paths travel
    /// sorted and deduplicated; a path with whitespace, or more paths than
    /// the bound, sends the crates instead; a change that leaves the roster
    /// has none, `..` has none, and targets without the recipe-checks gate
    /// have none. The dry run prints the scope on its own line under the
    /// check command, and only then.
    #[test]
    fn the_check_scope_is_the_confinement_the_cargo_narrowing_uses() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let check = vec!["check".to_string(), "recipe-checks".to_string()];
        let paths = |ps: &[&str]| ps.iter().map(|p| (*p).to_string()).collect::<Vec<_>>();
        assert_eq!(
            check_scope(&root, &paths(&["td-compositor/src/main.rs"]), &check),
            Some(paths(&["td-compositor/src/main.rs"]))
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&[
                    "td-ui/src/lib.rs",
                    "td-compositor/src/main.rs",
                    "td-ui/src/face_file.rs",
                    "td-ui/src/lib.rs"
                ]),
                &check
            ),
            Some(paths(&[
                "td-compositor/src/main.rs",
                "td-ui/src/face_file.rs",
                "td-ui/src/lib.rs"
            ]))
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&["td-ui/src/lib.rs", "td-sh/spec/a b.txt"]),
                &check
            ),
            Some(paths(&["td-sh", "td-ui"]))
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&["net/src/infra/syntax.rs", "td-sh/spec/a b.txt"]),
                &check
            ),
            None
        );
        let many: Vec<String> = (0..SCOPE_PATHS_MAX / 16)
            .map(|i| format!("td-sh/tests/f{i:08}.rs"))
            .collect();
        assert_eq!(check_scope(&root, &many, &check), Some(paths(&["td-sh"])));
        assert_eq!(
            check_scope(&root, &paths(&["td-sh/src/lib.rs"]), &check),
            Some(paths(&["td-sh/src/lib.rs"]))
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&["td-sh/src/lib.rs", "builder/src/x.rs"]),
                &check
            ),
            None
        );
        assert_eq!(
            check_scope(&root, &paths(&["td-sh/../td-txt/x.rs"]), &check),
            None
        );
        assert_eq!(check_scope(&root, &[], &check), None);
        // Recipe sources travel as paths beside crate paths, and stand in
        // as `recipes`, which the evaluator takes for a miss, in the
        // fallback; a path outside both runs everything.
        assert_eq!(
            check_scope(
                &root,
                &paths(&["recipes/src/recipes/uutils.rs", "td-sh/src/lib.rs"]),
                &check
            ),
            Some(paths(&[
                "recipes/src/recipes/uutils.rs",
                "td-sh/src/lib.rs"
            ]))
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&["recipes/locks/uutils/Cargo.lock", "td-sh/a b.txt"]),
                &check
            ),
            Some(paths(&["recipes", "td-sh"]))
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&["recipes/src/recipes/uutils.rs", "DEVELOPMENT.md"]),
                &check
            ),
            None
        );
        assert_eq!(
            check_scope(&root, &paths(&["recipes/../builder/x.rs"]), &check),
            None
        );
        assert_eq!(
            check_scope(
                &root,
                &paths(&["td-sh/src/lib.rs"]),
                &paths(&["check-engine"])
            ),
            None
        );
        let out = path_output(&root, "td-sh/src/lib.rs");
        assert!(
            out.contains("  td-builder check check recipe-checks\n  recipe-checks scope: td-sh/src/lib.rs (TD_CHECK_SCOPE on the command above)\n"),
            "{out}"
        );
        assert!(!path_output(&root, "check.sh").contains("recipe-checks scope"));
        // A run of the recipe gate says it defers engine-only checks to main,
        // scoped or not; one that does not run it says nothing of it.
        assert!(out.contains("  recipe-checks defers to main"), "{out}");
        assert!(
            out.contains("(TD_CHECK_DEFER_ENGINE on the command above)"),
            "{out}"
        );
        assert!(runs_recipe_checks(&paths(&["check-engine", "check"])));
        assert!(runs_recipe_checks(&paths(&["recipe-checks"])));
        assert!(!runs_recipe_checks(&paths(&["check-engine"])));
        let pin = path_output(&root, "seed/seed-digests.txt");
        assert!(pin.contains(" recipe-checks "), "{pin}");
        // A seed's row is a component of its own, which never defers.
        assert!(pin.contains("  recipe-checks defers to main"), "{pin}");
    }

    /// A target the manifest declares outside the walked directories is read
    /// like the rest: a `tools/` binary that includes another crate's source
    /// makes its crate a reader, a declared file that is missing is an error,
    /// and a dependency's directory `path` is left to the name rule.
    #[test]
    fn a_target_declared_outside_the_source_dirs_is_scanned() {
        assert_eq!(
            manifest_target_paths(
                "[[bin]]\nname = \"t\"\npath = \"tools/t.rs\" # a tool\n# path = \"no.rs\"\n\
                 [lib]\n'path'='tools/lib#1.rs' # root\ntd-boot = { path = \"../td-boot\" }\n"
            ),
            ["tools/t.rs", "tools/lib#1.rs"]
        );
        assert!(manifest_names(
            "'path'='before#/../td-leaf/src/lib.rs' # td-other",
            "td-leaf"
        ));
        assert!(!manifest_names(
            "'path'='before#/../td-leaf/src/lib.rs' # td-other",
            "td-other"
        ));
        let _root_cleanup = crate::test_temp::TempDir::new("td-declared-target").unwrap();
        let root = _root_cleanup.join("fixture");
        let _ = std::fs::remove_dir_all(&root);
        for (rel, text) in [
            (
                "td-aa/Cargo.toml",
                "[package]\nname = \"td-aa\"\n[[bin]]\nname = \"t\"\npath = \"tools/t.rs\"\n",
            ),
            ("td-aa/src/lib.rs", "pub fn aa() {}\n"),
            (
                "td-aa/tools/t.rs",
                "const S: &str = include_str!(\"../../td-bb/src/lib.rs\");\n",
            ),
            (
                "td-bb/Cargo.toml",
                "[package]\nname = \"td-bb\"\n[dependencies.td-cc]\npath = \"../td-cc\"\n",
            ),
            ("td-bb/src/lib.rs", "pub fn bb() {}\n"),
            ("td-cc/Cargo.toml", "[package]\nname = \"td-cc\"\n"),
            ("td-cc/src/lib.rs", "pub fn cc() {}\n"),
        ] {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        }
        let krate = |name: &str| GateCrate {
            trusted_test_root: None,
            native_compositor_tests: false,
            native_fixture_feature: None,
            name: name.to_string(),
            path_dependencies: Vec::new(),
            path_dev_dependencies: Vec::new(),
            clippy_all_targets: false,
            test_args: None,
            gate_test_args: None,
        };
        let roster = vec![krate("td-aa"), krate("td-bb"), krate("td-cc")];
        let readers = crate_readers(&root, &roster).expect("readers");
        let of = |name: &str| -> Vec<String> {
            readers
                .iter()
                .filter(|(read, _)| read == name)
                .flat_map(|(_, its)| its.clone())
                .collect()
        };
        assert_eq!(of("td-bb"), ["td-aa"], "{readers:?}");
        assert_eq!(of("td-cc"), ["td-bb"], "{readers:?}");
        assert!(of("td-aa").is_empty(), "{readers:?}");
        std::fs::remove_file(root.join("td-aa/tools/t.rs")).unwrap();
        let err = crate_readers(&root, &roster).unwrap_err();
        assert!(err.contains("tools/t.rs"), "{err}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn selections_share_a_reader_graph_only_through_their_owner() {
        let dir = crate::test_temp::TempDir::new("td-reader-graph-owner").unwrap();
        let one = dir.join("one");
        let two = dir.join("two");
        for (root, reads) in [
            (&one, "include_str!(\"../../td-aa/src/lib.rs\");"),
            (&two, ""),
        ] {
            for (name, source) in [("td-aa", ""), ("td-bb", reads)] {
                std::fs::create_dir_all(root.join(name).join("src")).unwrap();
                std::fs::write(root.join(name).join("src/lib.rs"), source).unwrap();
                std::fs::write(
                    root.join(name).join("Cargo.toml"),
                    format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
                )
                .unwrap();
            }
        }
        let changed = ["td-aa/Cargo.toml".to_string()];
        let admission = allocation::Alloc::UNLIMITED;
        let mut render = ReaderGraphMemo::default();
        let mut journal = ReaderGraphMemo::default();
        let output = super::path_output(&admission, Some(&mut render), &one, &changed[0]);
        assert!(output.contains("td-bb/Cargo.toml"), "{output}");
        let address = |owner: &ReaderGraphMemo| {
            assert_eq!(owner.root.as_deref(), Some(one.as_path()));
            assert_eq!(owner.graph.readers.len(), 2);
            owner.graph.readers.as_ptr()
        };
        let held = address(&render);
        cleared_preflights(
            &admission,
            Some(&mut journal),
            &one,
            &changed,
            &canonical_preflight(),
        )
        .unwrap();
        let independent = address(&journal);
        assert_ne!(held, independent);
        super::path_output(&admission, Some(&mut journal), &one, &changed[0]);
        cleared_preflights(
            &admission,
            Some(&mut render),
            &one,
            &changed,
            &canonical_preflight(),
        )
        .unwrap();
        assert_eq!(address(&render), held);
        assert_eq!(address(&journal), independent);

        let roster = discover_gate_crates(&one).unwrap();
        assert_eq!(
            journal.graph(&one, &roster).unwrap().readers[0].1,
            ["td-bb"]
        );
        assert!(journal.graph(&two, &roster).unwrap().readers[0]
            .1
            .is_empty());
        assert_eq!(journal.graph(&two, &roster[..1]).unwrap().readers.len(), 1);
        assert_eq!(render.graph(&one, &roster).unwrap().readers[0].1, ["td-bb"]);

        // A closure reads a consumer once, and never for another tree.
        assert!(render.consumers.is_empty());
        let mut read = |held: &str| {
            let output =
                super::path_output(&admission, Some(&mut render), &one, "td-aa/src/lib.rs");
            assert!(output.contains("td-bb/Cargo.toml"), "{output}");
            assert_eq!(render.consumers.len(), 1);
            let bb = render.consumers.get_mut("td-bb").unwrap();
            assert!(bb.manifest.ends_with(held), "{}", bb.manifest);
            bb.manifest.push_str("# held\n");
        };
        read("version = \"0.1.0\"\n");
        read("# held\n");
        render.graph(&two, &roster).unwrap();
        assert!(render.consumers.is_empty());
    }

    /// The one-pass scan finds exactly the crate directories the one-name
    /// oracle does: on each boundary case alone, against a stated answer,
    /// and over every roster crate's own sources, each crate asked of each.
    #[test]
    fn one_pass_crate_dir_scan_matches_the_one_name_oracle() {
        let krate = |name: &str| GateCrate {
            trusted_test_root: None,
            native_compositor_tests: false,
            native_fixture_feature: None,
            name: name.to_string(),
            path_dependencies: Vec::new(),
            path_dev_dependencies: Vec::new(),
            clippy_all_targets: false,
            test_args: None,
            gate_test_args: None,
        };
        let both = |text: &str, roster: &[GateCrate]| {
            let mut got: Vec<String> = Vec::new();
            each_crate_dir_named(text, roster, |k| push_unique(&mut got, &k.name));
            got.sort_unstable();
            let want: Vec<String> = roster
                .iter()
                .filter(|k| names_crate_dir(text, &k.name))
                .map(|k| k.name.clone())
                .collect();
            (got, want)
        };
        // `sh` is a strict suffix of `td-sh`, and `td-sh` a prefix of
        // `td-shell`.
        let roster = [
            krate("a_b"),
            krate("sh"),
            krate("td-sh"),
            krate("td-shell"),
            krate("td-ui"),
        ];
        // One case per text, so no other match in it can hide a miss.
        for (text, named) in [
            ("\"../td-shell/src/x.rs\"", &["td-shell"][..]),
            ("td-shell", &[]),
            ("abc-td-sh/bin", &[]),
            ("xtd-ui/", &[]),
            ("\u{e9}td-ui/", &[]),
            ("\u{2192}td-ui/", &["td-ui"]),
            ("(td-ui/a", &["td-ui"]),
            ("td-sh/", &["td-sh"]),
            ("-sh/", &[]),
            (" sh/", &["sh"]),
            ("/a_b/ a_b//", &["a_b"]),
            ("//td-sh", &[]),
            ("", &[]),
            ("/", &[]),
        ] {
            let (got, want) = both(text, &roster);
            assert_eq!(got, want, "{text:?}");
            assert_eq!(got, named, "{text:?}");
        }
        let root = repo_root();
        let Ok(mut roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        roster.sort_unstable_by(|a, b| a.name.cmp(&b.name));
        let mut edges = 0;
        for reader in &roster {
            let (text, _) = crate_reader_inputs(&root, reader).unwrap();
            let (got, want) = both(&text, &roster);
            edges += got.len();
            assert_eq!(got, want, "{}", reader.name);
        }
        assert!(edges > 0, "the repository's crates name each other");
    }

    /// The two name tests, in both directions: the directory form finds a
    /// wrapped argument and a path built away from its read, and neither form
    /// matches a longer name or a comment.
    #[test]
    fn a_reader_is_found_however_the_path_is_spelled_and_prefixes_are_not() {
        assert!(names_crate_dir(
            "#[path = \"../../td-busd/src/wire.rs\"]",
            "td-busd"
        ));
        assert!(names_crate_dir(
            "include_str!(\n    \"../../td-busd/spec/x\"\n)",
            "td-busd"
        ));
        assert!(names_crate_dir(
            "let p = root.join(\"td-boot/src/x.rs\");\nread(p)",
            "td-boot"
        ));
        assert!(!names_crate_dir("\"../td-shell/src/x.rs\"", "td-sh"));
        assert!(!names_crate_dir("\"xtd-sh/src/x.rs\"", "td-sh"));
        assert!(!names_crate_dir("\"td-sh\"", "td-sh"));
        assert!(!names_crate_dir(
            &strip_line_comments("// see td-compositor/DESIGN.md\nlet x = 1;"),
            "td-compositor"
        ));
        assert!(manifest_names(
            "td-boot = { path = \"../td-boot\" }",
            "td-boot"
        ));
        assert!(!manifest_names(
            "# td-boot = { path = \"../td-boot\" }",
            "td-boot"
        ));
        assert!(!manifest_names(
            "td-booted = 1\nname = \"td-bootloader\"",
            "td-boot"
        ));
    }

    /// A tree the scan cannot read is an error, not a crate that reads
    /// nothing: only a genuinely absent optional directory is empty.
    #[test]
    fn an_unreadable_source_tree_is_an_error_not_an_empty_scan() {
        use std::os::unix::fs::PermissionsExt;
        let _root_cleanup = crate::test_temp::TempDir::new("td-sources-under").unwrap();
        let root = _root_cleanup.join("fixture");
        let _ = std::fs::remove_dir_all(&root);
        let sealed = root.join("src/sealed");
        std::fs::create_dir_all(&sealed).unwrap();
        std::fs::write(root.join("src/lib.rs"), "fn a() {} // td-sh/x\n").unwrap();
        std::fs::write(sealed.join("m.rs"), "fn b() {}\n").unwrap();
        let readable = sources_under(&root.join("src"), true).expect("a readable tree");
        assert!(readable.contains("fn a() {}") && readable.contains("fn b() {}"));
        assert!(
            !readable.contains("td-sh/"),
            "comments must be stripped: {readable:?}"
        );
        assert_eq!(
            sources_under(&root.join("tests"), false).expect("absent optional"),
            ""
        );
        assert!(
            sources_under(&root.join("tests"), true).is_err(),
            "absent required"
        );
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o000)).unwrap();
        let got = sources_under(&root.join("src"), true);
        std::fs::set_permissions(&sealed, std::fs::Permissions::from_mode(0o755)).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        if std::fs::metadata("/proc/self").is_ok() && is_root() {
            eprintln!("SKIP: root reads a sealed directory");
            return;
        }
        assert!(
            got.is_err(),
            "an unlistable subdirectory must be an error: {got:?}"
        );
    }

    fn is_root() -> bool {
        std::fs::read_to_string("/proc/self/status")
            .ok()
            .and_then(|s| {
                s.lines()
                    .find(|l| l.starts_with("Uid:"))
                    .map(|l| l.contains("\t0\t"))
            })
            .unwrap_or(false)
    }

    /// Every module reached through a `crate::`/`super::` path, however it is
    /// spelled — a `use` line, a `pub use`, an alias, or an inline call in a
    /// function body. Parsing `use crate::` lines alone missed all but the
    /// first, and `affected.rs` itself reaches `crate::gates` that way.
    ///
    /// A braced list (`use crate::{a, b}`) names no single module and is
    /// recorded as `{`, so it is REFUSED rather than silently skipped.
    fn crate_paths_named(text: &str) -> Vec<String> {
        let mut out: Vec<String> = Vec::new();
        for prefix in ["crate::", "super::"] {
            let mut rest = text;
            while let Some(at) = rest.find(prefix) {
                let tail = rest.get(at.saturating_add(prefix.len())..).unwrap_or("");
                let ident: String = tail
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                let name = match ident.is_empty() {
                    true => tail.chars().next().map(String::from).unwrap_or_default(),
                    false => ident,
                };
                if !name.is_empty() && !out.contains(&name) {
                    out.push(name);
                }
                rest = tail;
            }
        }
        out
    }

    /// Source with COMMENTS cut away, STRING-AWARE, with string state reset
    /// per LINE.
    ///
    /// String-aware because a `//` inside a literal is not a comment, and
    /// cutting there deletes the rest of the line — including a `--name-only`
    /// this scan exists to see; `git -c url.https://x.insteadOf=y ...` is the
    /// shape that does it.
    ///
    /// Per line because a plain quote toggle is WRONG about this tree: a
    /// `'"'` char literal opens a string that never closes, and `builder/src`
    /// is full of them (`drv.rs`, `stage0.rs`, `check_loop.rs`,
    /// `main.rs`). Resetting bounds what one costs to its own line. The price
    /// is that a literal genuinely spanning lines is read as CODE from its
    /// second line on, which callers that can rule those literals out should
    /// not pay — `lex` is that door.
    ///
    /// BLOCK comments go too, and that is not tidiness: a comment is the one
    /// place `--no-renames` can sit inside an argv without reaching git, so
    /// `/* TODO: add --no-renames */` beside a bare query would satisfy the
    /// rule outright. They NEST in Rust, so the depth is counted rather than
    /// the first `*/` taken. Depth crosses lines in BOTH forms: a block
    /// comment has no per-line ambiguity to protect against.
    fn strip_comments(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        let mut depth = 0usize;
        for line in text.lines() {
            let mut in_str = false;
            let mut esc = false;
            let mut kept = String::with_capacity(line.len());
            let mut it = line.char_indices().peekable();
            while let Some((i, c)) = it.next() {
                let rest = line.get(i..).unwrap_or_default();
                if depth > 0 {
                    if rest.starts_with("/*") {
                        depth = depth.saturating_add(1);
                        it.next();
                    } else if rest.starts_with("*/") {
                        depth = depth.saturating_sub(1);
                        it.next();
                    }
                    continue;
                }
                if in_str {
                    kept.push(c);
                    match c {
                        _ if esc => esc = false,
                        '\\' => esc = true,
                        '"' => in_str = false,
                        _ => {}
                    }
                    continue;
                }
                if rest.starts_with("//") {
                    break;
                }
                if rest.starts_with("/*") {
                    depth = 1;
                    it.next();
                    continue;
                }
                if c == '"' {
                    in_str = true;
                }
                kept.push(c);
            }
            out.push_str(&kept);
            out.push('\n');
        }
        out
    }

    /// The length in CHARS of the char literal at `at`, or `None` where that
    /// `'` opens a LIFETIME or a loop label instead.
    ///
    /// Both spellings begin with the same character, and telling them apart is
    /// what lets `lex` rewrite a literal whose CONTENT would desynchronise
    /// something downstream — `'"'` is a string delimiter to every quote
    /// toggle that reads `lex`'s output, and `'['`/`']'` are brackets to
    /// `bracket_spans`, which would hand back a span belonging to a different
    /// argv.
    ///
    /// It is decidable by LOOKAHEAD, which is how rustc decides it: a literal
    /// is one character or one escape between two quotes, and a lifetime is an
    /// identifier with no closing quote at all — so `'a'` is a literal and
    /// `'a` in `&'a str` is not, whatever follows either. The earlier form
    /// matched four fixed SPELLINGS instead and so had no notion of a closing
    /// quote, which review walked out through: `'a'['b']` matched `'['` across
    /// the close of `'a'` and deleted a bracket, which can close an argv span
    /// early and let a bare query inherit a neighbour's flag. Recognising the
    /// literal WHOLE is what retires that, and with it the caveat that this
    /// only held outside a macro token tree.
    fn char_literal_len(chars: &[char], at: usize) -> Option<usize> {
        let get = |n: usize| chars.get(at.saturating_add(n)).copied();
        let hex = |n: usize| get(n).is_some_and(|c| c.is_ascii_hexdigit());
        if get(0) != Some('\'') {
            return None;
        }
        // The index of the char that must be the CLOSING quote. A lifetime
        // never begins with a backslash, so `'\` is a literal whatever
        // follows; what the escape decides is only how long it is.
        let close = match get(1)? {
            '\\' => match get(2)? {
                'x' if hex(3) && hex(4) => 5,
                'u' => {
                    if get(3) != Some('{') {
                        return None;
                    }
                    // Six is Rust's own cap on the digits, so a run longer
                    // than that is not a literal and must not be walked past.
                    let digits = (4..10).take_while(|n| hex(*n)).count();
                    let end = 4usize.saturating_add(digits);
                    if get(end) != Some('}') {
                        return None;
                    }
                    end.saturating_add(1)
                }
                'x' => return None,
                _ => 3,
            },
            // `''` is not a literal, and reading it as one would consume the
            // quote that opens the NEXT one.
            '\'' | '\n' | '\r' | '\t' => return None,
            _ => 2,
        };
        (get(close) == Some('\'')).then(|| close.saturating_add(1))
    }

    /// Whether the `r` at `at` OPENS a raw string rather than ending an
    /// identifier.
    ///
    /// Asked only from CODE state, which is what makes it answerable: inside a
    /// string `"-r"` the question never arises, and that is the false red this
    /// replaced — two rounds of review wrote `"other"` and `"-r"` followed by a
    /// comment ending in `\"`, and watched a heuristic read the text between
    /// them as raw content. In code the only remaining question is whether the
    /// `r` ends an identifier, since `foor"x"` is not a raw string and `foo
    /// r"x"` is.
    fn opens_raw(chars: &[char], at: usize) -> bool {
        let back = |n: usize| at.checked_sub(n).and_then(|p| chars.get(p)).copied();
        let boundary = match back(1) {
            // The prefix letters are not the boundary, so it is one further
            // back; anything else IS the boundary. `f` is here for `lex`'s
            // reason: it is not a prefix Rust has, and reading one it never
            // adds costs nothing.
            Some('b' | 'c' | 'f') => back(2),
            other => other,
        };
        match boundary {
            None => true,
            // `#` is part of an identifier here rather than a boundary,
            // because `r#r"x"` is a RAW IDENTIFIER named `r` followed by an
            // ordinary string — review read the second `r` as a raw-string
            // opener, which desynchronises the rest of the file. It costs a
            // raw string opening immediately after a `#`, which needs either
            // a just-CLOSED raw string (`r#""#r"`) or a macro token tree, and
            // no valid Rust in this tree writes either.
            Some(c) => !c.is_alphanumeric() && c != '_' && c != '#',
        }
    }

    /// `rest` past the whitespace and comments that decide nothing, which is
    /// what rustc skips before asking whether a `#!` opened a shebang or an
    /// inner attribute.
    fn past_trivia(rest: &str) -> &str {
        let mut at = rest.trim_start();
        loop {
            at = match at.strip_prefix("//") {
                Some(line) => match line.split_once('\n') {
                    Some((_, after)) => after.trim_start(),
                    None => "",
                },
                None => match at.strip_prefix("/*") {
                    // Not nested: `/*` inside is a comment to rustc too, and
                    // the only question here is where the FIRST `[` is.
                    Some(block) => match block.split_once("*/") {
                        Some((_, after)) => after.trim_start(),
                        None => "",
                    },
                    None => return at,
                },
            };
        }
    }

    /// `text` with comments cut away and every RAW string rewritten as an
    /// ordinary one.
    ///
    /// TOTAL: there is no text it declines to read. An earlier form returned
    /// the one construct it could not settle and the caller skipped that file,
    /// which review showed was the silent skip in a new place — the escape was
    /// answered by `strip_comments`, a per-line toggle that loses a query for
    /// three reasons of which prose is only one, so a file carrying both a
    /// query and a `'"'` went unjudged. Five `builder/src` files carry that
    /// literal today.
    ///
    /// This is a lexer rather than a quote toggle, and it is here because the
    /// toggle kept being wrong in ways that were silent PASSES. It reads what
    /// Rust reads: a shebang first line, line and nested block comments,
    /// ordinary strings with their escapes — across lines, which a toggle
    /// resetting per line gets wrong — and raw strings by hash count.
    ///
    /// It REWRITES rather than merely reads them because `bracket_spans` and
    /// `string_span` see this output and are quote toggles themselves. A raw
    /// string's content may hold a bare `"`, which would desynchronise both to
    /// the end of the file; emitted as an ordinary literal, with `"` and `\`
    /// escaped, it means the same thing to them. Nothing a query is made of —
    /// a flag, a subcommand, a path — is changed by that escaping.
    fn lex(text: &str) -> String {
        let mut out = String::with_capacity(text.len());
        // A BOM is not Rust either, and rustc removes it BEFORE looking for a
        // shebang — so a file carrying both would keep its shebang here and
        // read it as code.
        let start = text.strip_prefix('\u{feff}').unwrap_or(text);
        // A shebang is not Rust and rustc skips it whole. It may hold anything,
        // an unmatched quote included, and reading one as code carried a string
        // into the file under it.
        // `#! [attr]` with a space is an INNER ATTRIBUTE to rustc, which skips
        // whitespace AND COMMENTS before deciding, so the bracket is looked for
        // past both. Whitespace alone was not enough: `#!/*` opening a comment
        // that closes lines later is an attribute to rustc and was a shebang
        // here, and cutting only its first line left the REST of that comment
        // to be read as code — an unmatched quote in it then swallowed the
        // file, silently.
        let body = match start.strip_prefix("#!") {
            Some(rest) if !past_trivia(rest).starts_with('[') => match rest.split_once('\n') {
                Some((_, after)) => {
                    // Its NEWLINE survives, as a comment's does: what is left
                    // has the line structure the file had, and a line number
                    // read off this output is the file's own.
                    out.push('\n');
                    after
                }
                None => "",
            },
            _ => start,
        };
        let chars: Vec<char> = body.chars().collect();
        let mut i = 0usize;
        while let Some(&c) = chars.get(i) {
            let next = chars.get(i.saturating_add(1)).copied();
            // A char literal, in code, is rewritten to a fixed harmless one:
            // its content is never part of a query, and left alone it can be
            // a quote or a bracket to something reading this output.
            // Neutralised rather than refused, since `lex` having no failure
            // to report is what leaves the scan no path that DECLINES to
            // judge a file — where its last silent skip lived. Read before
            // the quote below, since a literal's own quotes are the
            // misreading being closed.
            if c == '\'' {
                if let Some(len) = char_literal_len(&chars, i) {
                    out.push_str("'x'");
                    i = i.saturating_add(len);
                    continue;
                }
            }
            // Comments next: inside neither a string nor a raw one, `//` and
            // `/*` are the only things that are not code.
            if c == '/' && next == Some('/') {
                while chars.get(i).is_some_and(|ch| *ch != '\n') {
                    i = i.saturating_add(1);
                }
                continue;
            }
            if c == '/' && next == Some('*') {
                let mut depth = 1usize;
                i = i.saturating_add(2);
                while depth > 0 {
                    match (
                        chars.get(i).copied(),
                        chars.get(i.saturating_add(1)).copied(),
                    ) {
                        (None, _) => break,
                        (Some('/'), Some('*')) => {
                            depth = depth.saturating_add(1);
                            i = i.saturating_add(2);
                        }
                        (Some('*'), Some('/')) => {
                            depth = depth.saturating_sub(1);
                            i = i.saturating_add(2);
                        }
                        // Newlines survive a comment, so what is left still has
                        // the line structure the file had.
                        (Some('\n'), _) => {
                            out.push('\n');
                            i = i.saturating_add(1);
                        }
                        _ => i = i.saturating_add(1),
                    }
                }
                continue;
            }
            // `f` is not a prefix Rust has: `fr"x"` is a reserved-prefix ERROR
            // today, so no valid file holds one. It is here because the cost of
            // being wrong is asymmetric — an unrecognised prefix is read as an
            // identifier and then an ordinary string, which for `fr"\"` cuts the
            // rest of the line and passes a bare query silently — while the cost
            // of recognising one Rust never adds is nothing, that spelling being
            // unwritable.
            if c == 'r' || (matches!(c, 'b' | 'c' | 'f') && next == Some('r')) {
                let at = if c == 'r' { i } else { i.saturating_add(1) };
                let mut j = at.saturating_add(1);
                let mut hashes = 0usize;
                while chars.get(j) == Some(&'#') {
                    hashes = hashes.saturating_add(1);
                    j = j.saturating_add(1);
                }
                if chars.get(j) == Some(&'"') && opens_raw(&chars, at) {
                    out.push('"');
                    i = j.saturating_add(1);
                    // A raw string ends at the FIRST `"` followed by its own
                    // hash count, and holds no escapes at all — which is why a
                    // toggle read `r"\"` as still open and this does not.
                    loop {
                        match chars.get(i).copied() {
                            None => break,
                            Some('"')
                                if (1..=hashes)
                                    .all(|k| chars.get(i.saturating_add(k)) == Some(&'#')) =>
                            {
                                out.push('"');
                                i = i.saturating_add(hashes).saturating_add(1);
                                break;
                            }
                            Some(ch) => {
                                if ch == '"' || ch == '\\' {
                                    out.push('\\');
                                }
                                out.push(ch);
                                i = i.saturating_add(1);
                            }
                        }
                    }
                    continue;
                }
            }
            if c == '"' {
                out.push(c);
                i = i.saturating_add(1);
                let mut esc = false;
                while let Some(&ch) = chars.get(i) {
                    out.push(ch);
                    i = i.saturating_add(1);
                    match ch {
                        _ if esc => esc = false,
                        '\\' => esc = true,
                        '"' => break,
                        _ => {}
                    }
                }
                continue;
            }
            out.push(c);
            i = i.saturating_add(1);
        }
        out
    }

    /// `--no-renames` present as an ARGUMENT of `span` rather than anywhere in
    /// its bytes. `&["diff", "--format=--no-renames", "--name-only"]` names the
    /// flag without ever passing it, and a `contains` reads that as compliance.
    ///
    /// `--no-renames` present as a WHOLE ARGUMENT of `span` rather than
    /// anywhere in its bytes. `&["diff", "--format=--no-renames",
    /// "--name-only"]` names the flag without ever passing it, and a
    /// `contains` reads that as compliance.
    ///
    /// WHAT SPLITS the span into arguments is the difference between the two
    /// kinds, which is why the caller says which it found, and neither split
    /// is a rule about the characters ADJACENT to the flag — three rounds of
    /// review took that apart one adjacency at a time. A SHELL string is
    /// split by the shell on whitespace, and the quotes that survived Rust's
    /// own escaping are then removed from each word: `git diff
    /// \"--no-renames\"` really does pass the flag, while
    /// `core.pager='--no-renames'` is ONE word forming the config value
    /// `core.pager=--no-renames`, which git accepts and which is not the
    /// flag. An ARGV literal is split by Rust at its unescaped quotes, so an
    /// argument is the whole text between two of them — `"ignored
    /// --no-renames"` is one argument git never reads the flag out of, and
    /// the escaped quotes `lex` writes when it rewrites a raw string are
    /// content rather than a split.
    fn passes_no_renames(span: &str, needle_at: Option<usize>) -> bool {
        const FLAG: &str = "--no-renames";
        if let Some(at) = needle_at {
            let command = shell_command_at(span, at);
            return shell_words(command).iter().any(|word| word == FLAG);
        }
        let mut inside = false;
        let mut argument = String::new();
        let mut esc = false;
        // `--` ends git's option parsing, so everything after it is a
        // pathspec: `&["diff", "--name-only", "--", "--no-renames"]` names a
        // FILE by that name and passes git no flag at all.
        let mut pathspecs = false;
        for (i, c) in span.char_indices() {
            if esc {
                argument.push(c);
                esc = false;
                continue;
            }
            match c {
                '\\' if inside => {
                    esc = true;
                    argument.push(c);
                }
                '"' => {
                    // A DIRECT element of the array, which is what an argument
                    // is: a literal inside a nested expression is not one, and
                    // `concat!("core.pager=x ", "--no-renames")` builds a
                    // single CONFIG VALUE git accepts while lending the argv a
                    // flag it never receives. Read off what FOLLOWS the
                    // closing quote, since that is where an element ends.
                    let after = span
                        .get(i.saturating_add(1)..)
                        .and_then(|t| t.trim_start().chars().next());
                    if inside && matches!(after, Some(',' | ']') | None) {
                        if argument == "--" {
                            pathspecs = true;
                        } else if !pathspecs && argument == FLAG {
                            return true;
                        }
                    }
                    argument.clear();
                    inside = !inside;
                }
                _ if inside => argument.push(c),
                _ => {}
            }
        }
        false
    }

    /// The declaration this tree opens its test modules with.
    const TEST_MOD: &str = "#[cfg(test)]\nmod tests";

    /// `lexed` with its test module CUT OUT, or `None` where the module cannot
    /// be found whole.
    ///
    /// Cut out rather than truncated at, which is the difference between
    /// scanning a file and scanning the top of one. An earlier form kept
    /// everything ABOVE the marker and so read a file's tail only when the
    /// module happened to end it — `recipes/src/recipes/td-sh.rs` declares
    /// `pub fn recipe()` 32 lines BELOW its tests, and that code went unjudged
    /// with nothing downstream able to say so: the `checked > 0` control stays
    /// satisfied by the other files. Review found the hazard by construction;
    /// the live file was found by looking.
    ///
    /// Excluded rather than scanned because the tests below must issue a bare
    /// `--name-only` as their positive control, and a rule that refused those
    /// would be a rule against demonstrating itself.
    ///
    /// Split at the test MODULE rather than at the first `#[cfg(test)]`: that
    /// attribute also gates single items — `builder/src/main.rs` has one on a
    /// `mod` DECLARATION at line 30 — and splitting there discarded the other
    /// 13 000 lines of that file while the count downstream stayed satisfied
    /// by other files.
    ///
    /// TWICE is refused rather than resolved: nothing in this tree writes two,
    /// so refusing costs nothing and guessing costs the scan. Both the marker
    /// and the braces are read off `blank_strings(lexed)`, so a literal
    /// holding either is data rather than structure — `lex` has already taken
    /// the comments, which leaves no way to write one that is not code.
    fn shipped_half(lexed: &str) -> Option<String> {
        let code = blank_strings(lexed);
        if code.matches(TEST_MOD).count() > 1 {
            return None;
        }
        let Some(at) = code.find(TEST_MOD) else {
            return Some(lexed.to_string());
        };
        let body = at.saturating_add(TEST_MOD.len());
        // `mod tests;` would send the walk below to the next brace group in
        // the file and cut THAT out instead, which is a silent under-scan of
        // whatever lies between. Nothing here writes one, so it is refused.
        if !code.get(body..)?.trim_start().starts_with('{') {
            return None;
        }
        let mut depth = 0usize;
        let mut end = None;
        for (n, c) in code.get(body..)?.char_indices() {
            match c {
                '{' => depth = depth.saturating_add(1),
                '}' => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end = Some(body.saturating_add(n).saturating_add(1));
                        break;
                    }
                }
                _ => {}
            }
        }
        let (above, below) = (lexed.get(..at)?, lexed.get(end?..)?);
        Some(format!("{above}{below}"))
    }

    /// `lexed` with the CONTENT of every string literal blanked, byte offsets
    /// preserved so a position found in the result indexes the input.
    ///
    /// Only sound on `lex`'s output, where every string is an ordinary one
    /// with its escapes intact: raw strings are already rewritten and comments
    /// are already gone, so a quote here always delimits. Newlines survive for
    /// `lex`'s reason — what is left has the line structure the file had.
    fn blank_strings(lexed: &str) -> String {
        let mut out = String::with_capacity(lexed.len());
        let mut chars = lexed.chars();
        while let Some(c) = chars.next() {
            out.push(c);
            if c != '"' {
                continue;
            }
            let mut esc = false;
            for ch in chars.by_ref() {
                let closing = !esc && ch == '"';
                esc = !esc && ch == '\\';
                match ch {
                    _ if closing => out.push('"'),
                    '\n' => out.push('\n'),
                    // Spaces per BYTE rather than per char: the offsets this
                    // hands back index the input, which is the whole of why
                    // the blanking is length-preserving.
                    other => out.extend(std::iter::repeat_n(' ', other.len_utf8())),
                }
                if closing {
                    break;
                }
            }
        }
        out
    }

    /// The one COMMAND of `span` that holds the needle at `at`.
    ///
    /// A shell string can carry several, and a flag in one of them is not a
    /// flag in another: `git diff --name-only; git log --no-renames` passes
    /// git the flag on a query that does not take `--name-only` at all, and
    /// judging the whole string read that as compliance. Every separator is a
    /// bound in both directions — `;`, `&`, `|` and a newline sequence
    /// commands, and `(`, `)` and a backtick open or close a subshell, whose
    /// contents are a command of their own. Quotes suppress all of them, which
    /// is what keeps `core.pager='a;b'` one command.
    ///
    /// Nothing shipped is multi-command today, so this closes a latent hole
    /// rather than a live one.
    fn shell_command_at(span: &str, at: usize) -> &str {
        const SEPARATORS: [char; 7] = [';', '&', '|', '\n', '(', ')', '`'];
        let mut start = 0usize;
        let mut quote: Option<char> = None;
        let mut chars = span.char_indices();
        while let Some((i, c)) = chars.next() {
            if c == '\\' {
                chars.next();
                continue;
            }
            match quote {
                Some(open) if c == open => quote = None,
                Some(_) => {}
                None if c == '"' || c == '\'' => quote = Some(c),
                None if SEPARATORS.contains(&c) => {
                    if i < at {
                        start = i.saturating_add(c.len_utf8());
                    } else {
                        return span.get(start..i).unwrap_or_default();
                    }
                }
                None => {}
            }
        }
        span.get(start..).unwrap_or_default()
    }

    /// `span` as a shell would split it into WORDS.
    ///
    /// Whitespace divides words only OUTSIDE quotes, and the quotes are then
    /// removed from the word they delimited — which is the whole of why this
    /// is a walk and not a `split_whitespace`. Both directions matter and a
    /// splitter without quote state gets one of them wrong whichever way it
    /// guesses: `core.pager='x --no-renames'` is ONE word, the config value
    /// git is handed, and `diff "--no-renames"` is two, the second of which
    /// really is the flag. Review measured both against the simpler rule.
    ///
    /// Rust's own escaping survives into the span, so `\"` is a quote the
    /// SHELL sees rather than a backslash it does.
    fn shell_words(span: &str) -> Vec<String> {
        let mut words = Vec::new();
        let mut word = String::new();
        let mut quote: Option<char> = None;
        let mut started = false;
        let mut chars = span.chars();
        while let Some(c) = chars.next() {
            let (c, escaped) = match c {
                '\\' => match chars.next() {
                    Some(next) => (next, true),
                    None => break,
                },
                other => (other, false),
            };
            match quote {
                Some(open) if c == open => quote = None,
                Some(_) => word.push(c),
                // A `#` beginning a word opens a sh COMMENT, so nothing
                // after it is passed to anything: `git diff --name-only #
                // --no-renames` names the flag where the shell will never
                // read it, which is the same evasion `passes_no_renames`
                // splits arguments to refuse. Quoted or mid-word it is an
                // ordinary character, which is why this sits here rather
                // than at the top of the loop.
                None if c == '#' && !escaped && !started => break,
                None if c == '"' || c == '\'' => {
                    quote = Some(c);
                    started = true;
                }
                None if c.is_ascii_whitespace() => {
                    if started {
                        words.push(std::mem::take(&mut word));
                        started = false;
                    }
                }
                None => {
                    word.push(c);
                    started = true;
                }
            }
        }
        if started {
            words.push(word);
        }
        words
    }

    /// Calls that change what this process's children inherit: its
    /// environment, directory, descriptors, namespaces, mounts, session,
    /// limits and priority. Each is matched at an identifier boundary
    /// before a call or turbofish (`calls_at_boundary`).
    const PROCESS_STATE_MUTATORS: &[&str] = &[
        "set_var",
        "remove_var",
        "set_current_dir",
        "enter_private_userns",
        "nice_self_for_builds",
        "map_userns_id",
        "unshare",
        "mount",
        "restrict_mount",
        "pivot_root",
        "umount2",
        "bring_loopback_up",
        "setsid",
        "set_pdeathsig",
        "mark_extra_descriptors_cloexec",
        "close_reaper_descriptors",
        "fork",
        "set_self_priority",
        "set_rlimit",
        "close",
    ];

    /// The `cfg_attr(...)` spans of `code`, however rustfmt wrapped them.
    fn cfg_attr_spans(code: &str) -> Vec<&str> {
        let mut spans = Vec::new();
        for (at, _) in code.match_indices("cfg_attr") {
            let rest = code.get(at..).unwrap_or("");
            let mut depth = 0usize;
            let mut end = rest.len();
            for (i, c) in rest.char_indices() {
                match c {
                    '(' => depth += 1,
                    ')' if depth == 1 => {
                        end = i;
                        break;
                    }
                    ')' => depth = depth.saturating_sub(1),
                    _ => {}
                }
            }
            spans.push(rest.get(..end).unwrap_or(rest));
        }
        spans
    }

    /// How often `code` calls `name` at an identifier boundary: followed by
    /// `(` or a turbofish, or named as `sys::name` at all.
    fn calls_at_boundary(code: &str, name: &str) -> usize {
        code.match_indices(name)
            .filter(|(at, _)| {
                let before = code.get(..*at).and_then(|t| t.chars().next_back());
                let after = code.get(at + name.len()..).unwrap_or("").trim_start();
                !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_')
                    && (after.starts_with('(')
                        || after.starts_with("::<")
                        || code.get(..*at).is_some_and(|t| t.ends_with("sys::")))
            })
            .count()
    }

    /// `needle` at an identifier boundary. A bare `contains` for a module name
    /// followed by `::` matches `already::` too — fail-safe, but it reds on
    /// the wrong file.
    fn names_at_boundary(text: &str, needle: &str) -> bool {
        let mut from = 0usize;
        while let Some(at) = text.get(from..).and_then(|t| t.find(needle)) {
            let abs = from.saturating_add(at);
            let before = text.get(..abs).and_then(|t| t.chars().next_back());
            if !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                return true;
            }
            from = abs.saturating_add(needle.len());
        }
        false
    }

    /// The premise `HOST_ONLY_ENGINE_SOURCES` rests on, checked rather than
    /// trusted, plus the mapping actually taking effect.
    ///
    /// The IN direction is the SOUNDNESS argument: the exemption says the
    /// from-source tier cannot catch a regression introduced by editing this
    /// file, which holds exactly when nothing that tier runs calls into it.
    /// The OUT direction is a bound on what the file may BECOME — it is not
    /// transitive and deliberately not asserted to be: `affected.rs` reaches
    /// `crate::gates` and `crate::check_loop`, so a closure assertion would be
    /// false today and the exemption does not rest on one.
    ///
    /// Both scans are TEXTUAL and n=1-shaped: a second roster entry would need
    /// the permitted-import set widened and the IN scan taught that two
    /// host-only modules may name each other.
    #[test]
    fn host_only_sources_are_not_reachable_from_the_engine() {
        let root = repo_root();
        let mut sources = Vec::new();
        collect_rs_files(&root.join("builder/src"), &mut sources);

        for rel in HOST_ONLY_ENGINE_SOURCES {
            let Some(stem) = rel
                .strip_prefix("builder/src/")
                .and_then(|f| f.strip_suffix(".rs"))
            else {
                panic!("{rel} is not a builder/src module path");
            };

            // The exemption must TAKE. This arm sits after five that claim
            // paths first, so an entry one of those already routes would be a
            // dead roster: exempt in the author's head and heavy in fact.
            let targets = last_check_targets(&path_output(&root, rel));
            assert!(
                targets.iter().any(|t| t == "check-engine"),
                "{rel} does not select check-engine: {targets:?}"
            );
            assert!(
                !targets.iter().any(|t| t == "check"),
                "{rel} still selects the full check, so its entry is dead: {targets:?}"
            );

            // OUT: the module reaches no engine module but the one it is
            // routed by. An inline `crate::store::…` here would widen what a
            // store change could break in it.
            //
            // Over the SHIPPED half only. `super::` is the crate root from a
            // top-level module — which is what makes `use super::store` worth
            // scanning for — but inside `mod tests` it is the module itself,
            // so `use super::*;` would read as a crate path. Test code is not
            // what the from-source tier runs either way.
            let whole = strip_comments(&std::fs::read_to_string(root.join(rel)).unwrap());
            let text = whole.split("#[cfg(test)]").next().unwrap_or_default();
            assert!(
                text.len() < whole.len(),
                "{rel} has no #[cfg(test)] module — the split is not doing what \
                 this scan assumes"
            );
            let named = crate_paths_named(text);
            // POSITIVE CONTROL, for the reason the IN scan has one: a scan
            // that finds nothing passes any roster.
            assert!(
                !named.is_empty(),
                "{rel} names no crate:: path at all — the scan is looking for \
                 the wrong thing"
            );
            for m in &named {
                assert_eq!(m, "affected", "{rel} reaches crate::{m}");
            }

            // IN: nothing but `main.rs` names it. A module the engine's own
            // code called would BE engine code, whatever this roster says.
            let mut named_by_main = false;
            for f in &sources {
                let body = strip_comments(&std::fs::read_to_string(f).unwrap());
                // Both spellings: `main.rs` declares the module and calls
                // `ready::main`, while another module would need
                // `crate::ready` — including through `use crate::ready as r`,
                // which names no `ready::` anywhere.
                let names = names_at_boundary(&body, &format!("{stem}::"))
                    || crate_paths_named(&body).iter().any(|m| m == stem);
                if f.ends_with(rel) {
                    continue;
                }
                if f.ends_with("builder/src/main.rs") {
                    named_by_main |= names;
                    continue;
                }
                assert!(
                    !names,
                    "{f:?} reaches {stem}, so it is not called only from the \
                     subcommand dispatch"
                );
            }
            assert!(
                named_by_main,
                "main.rs never names {stem} — the scan is looking for the \
                 wrong thing and would pass any roster"
            );
        }
    }

    /// The memo key's host-only set (`engine_set::HOST_ONLY`) is sound only
    /// if nothing a build verb runs can reach one of those files. Pinned over
    /// the shipped code of every `builder/src` file — `lex`ed, so a comment
    /// is gone and a literal spanning lines is a literal, and every column-0
    /// `#[cfg(test)] mod … { … }` cut out by a brace count over blanked
    /// literals — as these rules:
    ///
    /// 1. No engine file names a host-only module: as `stem::`, or after
    ///    `crate::`, `super::` or `self::`, bare or in a `{…}` group across
    ///    lines, read off the code with literals blanked, so a string can
    ///    neither hide one nor fake one.
    /// 2. No engine file includes a host-only file, by `include_str!`,
    ///    `include_bytes!`, `include!` or `#[path]` however spaced, the
    ///    marker found outside every literal and the path read from the one
    ///    that follows; an include whose argument is not one literal — a
    ///    `concat!`, which is how the gate runner reads the generated
    ///    registry, every `gate_defs/` file — is refused outright in an
    ///    engine file.
    /// 3. `main.rs` names a host-only module only on a line of the form
    ///    `Some("verb") … => stem::` every one of whose verb literals is in
    ///    `engine_set::HOST_ONLY_VERBS` (an or-pattern names each), and
    ///    never by a crate, self or super path or a `use` item (`use ready
    ///    as r;` at the crate root reaches the module without spelling
    ///    `ready::`), nor with a `#[macro_use]`, which would hand a host
    ///    module's macros to every module after it.
    /// 4. Every `impl` in a host-only file, `unsafe` or not — its header
    ///    joined to its `{`, however rustfmt broke it — is for a type a
    ///    host-only file declares, and a `crate::`-qualified target's module
    ///    is host-only (an unqualified `m::Type` is matched by its type name
    ///    alone): an `impl` on an engine type would let an engine caller run
    ///    host code without naming it.
    /// 5. No host-only file exports a macro or declares one at module
    ///    level: a macro is reached without its module's name.
    /// 6. No host-only file uses `unsafe` or a linkage attribute (a global
    ///    allocator, a link section, an exported symbol): each reaches
    ///    engine code, the runner's included, without a name.
    /// 7. No host-only file calls a `PROCESS_STATE_MUTATORS` entry, but the
    ///    gate body of `stage0-place-without-guix` (a verb run in a process
    ///    of its own, which no other host-only file names) once each: an
    ///    engine-keyed preflight inherits the state of the process that
    ///    spawns it, and its key holds only that process's engine code
    ///    (`CHECKS.md`, "Preflight verdict journal").
    ///
    /// A directory entry of the set is no module and is reached by path
    /// alone, which rule 2 covers. Positive controls: each host-only verb
    /// dispatches into a host-only module and no other verb does; the gate
    /// runner names the gate bodies and includes the registry by a composed
    /// path; `ready` names the routing; every host-only file module is named
    /// by the dispatch, declared by it, or named by another host-only file;
    /// each detector reads the shape it claims; and at least thirty engine
    /// files were scanned.
    #[test]
    fn engine_sources_never_name_a_host_only_module() {
        let root = repo_root();
        let src = root.join("builder/src");
        let mut sources = Vec::new();
        collect_rs_files(&src, &mut sources);
        let stems: Vec<String> = crate::engine_set::HOST_ONLY
            .iter()
            .filter_map(|e| e.strip_suffix(".rs"))
            .map(str::to_string)
            .collect();
        let names = |code: &str, stem: &str| {
            names_at_boundary(code, &format!("{stem}::"))
                || module_paths_named(code).iter().any(|m| m == stem)
        };
        let imports =
            |code: &str, stem: &str| use_items(code).iter().any(|item| word_in(item, stem));
        // Every verb literal of a dispatch line `Some("verb") … => stem::`,
        // read off the text with its literals intact; `None` for any other
        // line naming the stem.
        let dispatch_verbs = |text: &str, stem: &str| -> Option<Vec<String>> {
            let t = text.trim_start();
            t.starts_with("Some(\"").then_some(())?;
            let (pattern, rhs) = t.split_once("=> ")?;
            rhs.starts_with(&format!("{stem}::")).then_some(())?;
            // A guard's own literal is no verb.
            let pattern = pattern.split(" if ").next().unwrap_or(pattern);
            let verbs: Vec<String> = pattern
                .split('"')
                .skip(1)
                .step_by(2)
                .map(str::to_string)
                .collect();
            (!verbs.is_empty()).then_some(verbs)
        };

        struct Scanned {
            path: PathBuf,
            rel: String,
            host: bool,
            shipped: String,
            code: String,
        }
        let mut files: Vec<Scanned> = Vec::new();
        let mut host_types: Vec<String> = Vec::new();
        for f in &sources {
            let rel = f.strip_prefix(&src).unwrap().to_str().unwrap().to_string();
            let host = crate::engine_set::is_host_only(&rel);
            let lexed = lex(&std::fs::read_to_string(f).unwrap());
            let shipped = without_test_modules(&lexed, &rel);
            let code = blank_strings(&shipped);
            if host {
                for kw in ["struct", "enum", "trait", "union"] {
                    for name in declared(&code, kw) {
                        push_unique(&mut host_types, &name);
                    }
                }
            }
            files.push(Scanned {
                path: f.clone(),
                rel,
                host,
                shipped,
                code,
            });
        }

        let mut named: Vec<String> = Vec::new();
        let mut verbs_seen: Vec<String> = Vec::new();
        let mut engine_files = 0usize;
        for sc in &files {
            let Scanned {
                path,
                rel,
                host,
                shipped,
                code,
            } = sc;
            if *host {
                for stem in &stems {
                    if names(code, stem) {
                        push_unique(&mut named, stem);
                    }
                }
                for header in impl_headers(code) {
                    let (module, ty) = impl_target(&header).unwrap_or_else(|| {
                        panic!("{rel}: an impl header this scan cannot read: {header}")
                    });
                    match module {
                        Some(m) => assert!(
                            stems.contains(&m),
                            "{rel} implements {ty} from engine module {m}: an engine caller \
                             would run host code without naming it"
                        ),
                        None => assert!(
                            host_types.contains(&ty),
                            "{rel} implements {ty}, which no host-only file declares: an engine \
                             caller would run host code without naming it"
                        ),
                    }
                }
                assert!(
                    !code.contains("#[macro_export]")
                        && !code.lines().any(|l| l.starts_with("macro_rules!")),
                    "{rel} offers a macro: one is reached without its module's name"
                );
                // Rule 6: linkage reaches engine code without a name.
                for attribute in [
                    "global_allocator",
                    "link_section",
                    "no_mangle",
                    "export_name",
                    "#[used",
                    "panic_handler",
                ] {
                    assert!(
                        !code.contains(attribute),
                        "{rel} uses {attribute}: it would change engine code without naming it"
                    );
                }
                assert!(
                    !cfg_attr_spans(code)
                        .iter()
                        .any(|span| names_at_boundary(span, "used")),
                    "{rel} may apply `used` through cfg_attr"
                );
                assert!(
                    !names_at_boundary(code, "unsafe"),
                    "{rel} uses unsafe: a foreign call could change what a spawned \
                     preflight inherits"
                );
                // Rule 7: the process an engine-keyed preflight is spawned
                // from keeps the state its engine code gave it. Only the
                // `stage0-place-without-guix` body, a verb run in a process
                // of its own, enters a namespace and mounts.
                for mutator in PROCESS_STATE_MUTATORS {
                    let allowed = match (rel.as_str(), *mutator) {
                        ("gate_bodies.rs", "enter_private_userns" | "mount") => 1,
                        _ => 0,
                    };
                    assert_eq!(
                        calls_at_boundary(code, mutator),
                        allowed,
                        "{rel} calls {mutator}: an engine-keyed preflight spawned from \
                         this process would inherit state its key does not hold"
                    );
                }
                assert!(
                    !shipped.contains("oom_score_adj"),
                    "{rel} names the OOM score"
                );
                assert!(
                    rel == "gate_bodies.rs" || !code.contains("stage0_place_without_guix"),
                    "{rel} reaches the namespaced gate body in process"
                );
                continue;
            }
            engine_files += 1;
            let includes = included_paths(code, shipped).unwrap_or_else(|e| panic!("{rel}: {e}"));
            for literal in includes {
                let target = normalized(&path.parent().unwrap().join(&literal));
                if let Some(under) = target.strip_prefix(&src).ok().and_then(Path::to_str) {
                    assert!(
                        !crate::engine_set::is_host_only(under),
                        "{rel} includes host-only {under}: the memo key would not see it"
                    );
                }
            }
            for stem in &stems {
                if rel != "main.rs" {
                    assert!(
                        !names(code, stem),
                        "{rel} names host-only module {stem}: an engine file reaching it \
                         would make it engine code the memo key does not see"
                    );
                    continue;
                }
                if code.contains(&format!("mod {stem};")) {
                    push_unique(&mut named, stem);
                }
                assert!(
                    module_paths_named(code).iter().all(|m| m != stem),
                    "main.rs reaches {stem} by a crate/self/super path: the dispatch names it bare"
                );
                assert!(
                    !imports(code, stem),
                    "main.rs imports {stem}: the dispatch names it in its arm alone"
                );
                for (code_line, text_line) in code.lines().zip(shipped.lines()) {
                    if !names_at_boundary(code_line, &format!("{stem}::")) {
                        continue;
                    }
                    let verbs = dispatch_verbs(text_line, stem).unwrap_or_else(|| {
                        panic!(
                            "main.rs names {stem} outside a dispatch arm: {}",
                            text_line.trim()
                        )
                    });
                    for verb in verbs {
                        assert!(
                            crate::engine_set::HOST_ONLY_VERBS.contains(&verb.as_str()),
                            "main.rs routes `{verb}` into host-only {stem}: a verb a build may \
                             run would execute code the memo key does not see"
                        );
                        push_unique(&mut verbs_seen, &verb);
                    }
                    push_unique(&mut named, stem);
                }
            }
            if rel == "main.rs" {
                assert!(
                    !code
                        .lines()
                        .any(|l| l.trim_start().starts_with("#[macro_use]")),
                    "main.rs uses #[macro_use]: a host module's macros would reach every \
                     module after it"
                );
            }
        }
        assert!(engine_files >= 30, "{engine_files} engine files scanned");
        for stem in &stems {
            assert!(
                named.contains(stem),
                "{stem} is named by nothing — the scan is looking for the wrong thing"
            );
        }
        let mut expected: Vec<String> = crate::engine_set::HOST_ONLY_VERBS
            .iter()
            .map(|v| v.to_string())
            .collect();
        expected.sort();
        verbs_seen.sort();
        assert_eq!(
            verbs_seen, expected,
            "the verbs whose arms name a host-only module are exactly HOST_ONLY_VERBS"
        );

        // Positive controls over known edges and over each detector's shape.
        let by_rel = |rel: &str| files.iter().find(|s| s.rel == rel).unwrap();
        assert!(names(&by_rel("gates.rs").code, "gate_bodies"));
        // Rules 6 and 7: the pinned gate-body calls are found, and each
        // spelling a call can take.
        let bodies = &by_rel("gate_bodies.rs").code;
        assert_eq!(calls_at_boundary(bodies, "mount"), 1);
        assert_eq!(calls_at_boundary(bodies, "enter_private_userns"), 1);
        assert_eq!(
            calls_at_boundary(
                "std::env::set_var::<_, _>(k, v); env::set_var (k, v); sys::setsid;",
                "set_var"
            ),
            2
        );
        assert_eq!(calls_at_boundary("sys::setsid;", "setsid"), 1);
        let wrapped = "#[cfg_attr(\n    target_os = \"linux\",\n    used\n)]\nstatic X: u8 = 0;";
        assert!(cfg_attr_spans(wrapped)
            .iter()
            .any(|span| names_at_boundary(span, "used")));
        assert!(!cfg_attr_spans("#[cfg_attr(test, allow(unused))]")
            .iter()
            .any(|span| names_at_boundary(span, "used")));
        assert!(
            !blank_strings("fs::write(\"/proc/self/oom_score_adj\", b)").contains("oom_score_adj"),
            "the OOM score is a string, so it is read from the unblanked source"
        );
        assert_eq!(
            calls_at_boundary("remount(x); \"mount ns\"; mountpoint(x)", "mount"),
            0
        );
        let gates = by_rel("gates.rs");
        assert!(
            included_paths(&gates.code, &gates.shipped).is_err(),
            "the gate runner's composed registry include is the shape rule 2 refuses"
        );
        assert!(names(&by_rel("ready.rs").code, "affected"));
        assert!(
            !names(&by_rel("build.rs").code, "affected"),
            "the engine's build.rs is not host code"
        );
        for ty in ["GateSet", "SlotPool", "CheckError"] {
            assert!(
                host_types.contains(&ty.to_string()),
                "{ty} is declared host-side"
            );
        }
        assert!(
            imports("use crate::{\n    ready as r,\n};", "ready"),
            "a group across lines"
        );
        assert!(
            imports("pub(crate) use ready as r;", "ready") && !imports("use readying::x;", "ready")
        );
        assert!(
            imports("pub(in crate::x) use ready as r;", "ready")
                && imports("pub (crate) use ready;", "ready")
        );
        assert!(module_paths_named("use super::{check_loop as loops};")
            .contains(&"check_loop".to_string()));
        // A non-host stem: the from-source tier's own scan forbids this file
        // from spelling the `ready` path even in a literal.
        assert!(
            module_paths_named("self::check_memory::nproc").contains(&"check_memory".to_string())
        );
        let plain = "include_str!( \"a/b.rs\" ); #[path=\"c.rs\"]";
        assert_eq!(included_paths(plain, plain).unwrap(), ["a/b.rs", "c.rs"]);
        let composed = "include!(concat!(env!(\"OUT_DIR\"), \"/x.rs\"))";
        assert!(included_paths(composed, composed).is_err());
        let quoted = "let m = \"include_str!(\"; let p = \"gate_defs/x\";";
        assert_eq!(
            included_paths(&blank_strings(quoted), quoted).unwrap(),
            Vec::<String>::new()
        );
        assert_eq!(
            impl_target("impl<'a> fmt::Display for crate::drv::Drv<'a> {"),
            Some((Some("drv".into()), "Drv".into()))
        );
        assert_eq!(
            impl_target("impl SlotPool {"),
            Some((None, "SlotPool".into()))
        );
        assert_eq!(
            impl_target("impl<T: Clone> Wrap<T> {"),
            Some((None, "Wrap".into()))
        );
        assert_eq!(
            impl_target("impl Drop for super::gates::GateSet {"),
            Some((Some("gates".into()), "GateSet".into()))
        );
        assert_eq!(impl_target("    let x = 1;"), None);
        assert_eq!(
            impl_headers(
                "impl<'a, T: Long>\n    Trait for GateSet<'a>\n{\n    fn f() {}\n}\nimpl X {}\n"
            ),
            ["impl<'a, T: Long> Trait for GateSet<'a> {", "impl X {}"]
        );
        assert_eq!(impl_headers("impl\n    Y\n{\n"), ["impl Y {"]);
        assert_eq!(impl_target("impl Y {"), Some((None, "Y".into())));
        assert_eq!(
            impl_headers("unsafe impl Send for X {}\n"),
            ["unsafe impl Send for X {}"]
        );
        assert_eq!(
            impl_target("unsafe impl Send for crate::drv::Drv {}"),
            Some((Some("drv".into()), "Drv".into()))
        );
        assert_eq!(
            dispatch_verbs(
                "        Some(\"check\") if mode == \"x\" => check_loop::cli(args),",
                "check_loop"
            ),
            Some(vec!["check".into()])
        );
        let arm = "        Some(\"gate-run\" | \"gate-body\") => gates::cli(args),";
        assert_eq!(
            dispatch_verbs(arm, "gates"),
            Some(vec!["gate-run".into(), "gate-body".into()])
        );
        assert_eq!(dispatch_verbs(arm, "affected"), None);
        assert_eq!(
            dispatch_verbs(
                "        Some(\"check\") if x == 1 => check_loop::cli(args),",
                "check_loop"
            ),
            Some(vec!["check".into()])
        );

        /// `lexed` with every column-0 `#[cfg(test)]\nmod … { … }` cut out,
        /// braces counted over blanked literals, so what is left is the
        /// shipped code wherever it lies — between two test modules or after
        /// the last. A `#[cfg(test)] mod x;` declaration has no body and is
        /// left alone; a module that never closes is a loud error.
        fn without_test_modules(lexed: &str, rel: &str) -> String {
            let code = blank_strings(lexed);
            let mut out = String::with_capacity(lexed.len());
            let mut from = 0usize;
            let mut search = 0usize;
            while let Some(at) = code[search..].find("\n#[cfg(test)]\nmod ") {
                let attr = search + at + 1;
                let mod_start = attr + "#[cfg(test)]\n".len();
                let mod_end = code[mod_start..]
                    .find('\n')
                    .map_or(code.len(), |e| mod_start + e);
                let mod_line = &code[mod_start..mod_end];
                search = mod_end;
                if !mod_line.trim_end().ends_with('{') {
                    continue;
                }
                let open = mod_start + mod_line.rfind('{').unwrap();
                let mut depth = 0usize;
                let mut close = None;
                for (i, c) in code[open..].char_indices() {
                    match c {
                        '{' => depth += 1,
                        '}' => {
                            depth -= 1;
                            if depth == 0 {
                                close = Some(open + i);
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                let close = close.unwrap_or_else(|| panic!("{rel}: a test module never closes"));
                out.push_str(&lexed[from..attr]);
                from = close + 1;
                search = from;
            }
            out.push_str(&lexed[from..]);
            out
        }

        /// Every identifier `kw` declares in `code` (`pub struct GateSet {`,
        /// `pub(crate) enum X`), the keyword at a word boundary.
        fn declared(code: &str, kw: &str) -> Vec<String> {
            let mut out = Vec::new();
            let needle = format!("{kw} ");
            let mut from = 0usize;
            while let Some(at) = code[from..].find(&needle) {
                let abs = from + at;
                from = abs + needle.len();
                let before = code[..abs].chars().next_back();
                if before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                    continue;
                }
                let name: String = code[from..]
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect();
                if !name.is_empty() {
                    out.push(name);
                }
            }
            out
        }

        /// Every `impl` header in `code`, each joined from its first line to
        /// the line holding its `{`, single-spaced, so a header rustfmt broke
        /// across lines reads as one.
        fn impl_headers(code: &str) -> Vec<String> {
            let mut out = Vec::new();
            let mut header: Option<String> = None;
            for line in code.lines() {
                let t = line.trim();
                let starts = t
                    .strip_prefix("unsafe")
                    .map_or(t, str::trim_start)
                    .strip_prefix("impl")
                    .is_some_and(|r| r.is_empty() || r.starts_with('<') || r.starts_with(' '));
                if header.is_none() && starts {
                    header = Some(String::new());
                }
                if let Some(acc) = header.as_mut() {
                    if !acc.is_empty() {
                        acc.push(' ');
                    }
                    acc.push_str(t);
                    if t.contains('{') || t.ends_with(';') {
                        out.push(std::mem::take(acc));
                        header = None;
                    }
                }
            }
            out
        }

        /// What an `impl` header implements: the last path segment after
        /// `for`, or after `impl` and its generics, with the module a
        /// `crate::`/`super::` path names, if any (`super::` from a top-level
        /// module is the crate root). `None` for text that is no impl header.
        fn impl_target(header: &str) -> Option<(Option<String>, String)> {
            let header = header.trim_start();
            let rest = header
                .strip_prefix("unsafe")
                .map_or(header, str::trim_start)
                .strip_prefix("impl")?;
            let rest = match rest.strip_prefix('<') {
                Some(generics) => {
                    let mut depth = 1usize;
                    let mut end = None;
                    for (i, c) in generics.char_indices() {
                        match c {
                            '<' => depth += 1,
                            '>' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = Some(i);
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    &generics[end? + 1..]
                }
                None => rest.strip_prefix(' ')?,
            };
            let target = match rest.split_once(" for ") {
                Some((_, after)) => after,
                None => rest,
            };
            let mut target = target
                .trim_start()
                .trim_start_matches(|c: char| c == '&' || c == '(');
            loop {
                let t = target.trim_start();
                if let Some(r) = t.strip_prefix('\'') {
                    target = r.trim_start_matches(|c: char| c.is_ascii_alphanumeric() || c == '_');
                } else if let Some(r) = t.strip_prefix("mut ") {
                    target = r;
                } else if let Some(r) = t.strip_prefix("dyn ") {
                    target = r;
                } else {
                    target = t;
                    break;
                }
            }
            let path: String = target
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == ':')
                .collect();
            let segments: Vec<&str> = path.split("::").collect();
            let last = (*segments.last()?).to_string();
            if last.is_empty() {
                return None;
            }
            let module = match segments.first().copied() {
                Some("crate" | "super") if segments.len() > 2 => {
                    segments.get(1).map(|s| s.to_string())
                }
                _ => None,
            };
            Some((module, last))
        }

        /// Every literal an `include_str!`, `include_bytes!`, `include!` or
        /// `#[path …]` names, however spaced: the marker is found in `code`,
        /// where literals are blanked, so one inside a string is data; the
        /// path is read from `text` at the same offsets (`lex` has already
        /// made every raw string an ordinary one). An argument that is not
        /// one literal — a `concat!` — is an error: a composed path cannot
        /// be checked, so it is refused rather than passed over.
        fn included_paths(code: &str, text: &str) -> Result<Vec<String>, String> {
            let mut out = Vec::new();
            for marker in ["include_str!", "include_bytes!", "include!", "#[path"] {
                let mut from = 0usize;
                while let Some(at) = code[from..].find(marker) {
                    let abs = from + at;
                    let after = abs + marker.len();
                    from = after;
                    let skipped = code[after..]
                        .find(|c: char| !(c.is_whitespace() || c == '(' || c == '='))
                        .unwrap_or(code.len() - after);
                    let quote = after + skipped;
                    if code.get(quote..quote + 1) != Some("\"") {
                        return Err(format!(
                            "`{marker}` with no literal argument, refused as a composed path: {}",
                            text[abs..].lines().next().unwrap_or("").trim()
                        ));
                    }
                    let body = &text[quote + 1..];
                    let end = body.find('"').ok_or("an include literal never closes")?;
                    out.push(body[..end].to_string());
                }
            }
            Ok(out)
        }

        /// Every module named right after `crate::`, `super::` or `self::`:
        /// bare, or as the first segment of each entry of a `{…}` group
        /// there, across lines. A nested group's inner names are listed too
        /// — more names, never fewer, so the scan fails safe.
        fn module_paths_named(text: &str) -> Vec<String> {
            let ident = |s: &str| -> String {
                s.chars()
                    .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                    .collect()
            };
            let mut out = Vec::new();
            for prefix in ["crate::", "super::", "self::"] {
                let mut from = 0usize;
                while let Some(at) = text[from..].find(prefix) {
                    let start = from + at + prefix.len();
                    from = start;
                    let rest = &text[start..];
                    let Some(group) = rest.strip_prefix('{') else {
                        let name = ident(rest);
                        if !name.is_empty() {
                            out.push(name);
                        }
                        continue;
                    };
                    let mut depth = 1usize;
                    let mut end = group.len();
                    for (i, c) in group.char_indices() {
                        match c {
                            '{' => depth += 1,
                            '}' => {
                                depth -= 1;
                                if depth == 0 {
                                    end = i;
                                    break;
                                }
                            }
                            _ => {}
                        }
                    }
                    for entry in group[..end].split(',') {
                        let first = ident(entry.trim());
                        if !first.is_empty() {
                            out.push(first);
                        }
                    }
                }
            }
            out
        }

        /// Every `use` item — `use`, `pub use`, `pub(crate) use`,
        /// `pub(in …) use`, however spaced — from its first line to the
        /// line holding its `;`.
        fn use_items(text: &str) -> Vec<String> {
            let mut out = Vec::new();
            let mut item: Option<String> = None;
            for line in text.lines() {
                let t = line.trim_start();
                let after_pub = t.strip_prefix("pub").map(|r| {
                    let r = r.trim_start();
                    match r.strip_prefix('(') {
                        Some(inner) => inner.find(')').map_or("", |e| &inner[e + 1..]).trim_start(),
                        None => r,
                    }
                });
                let starts =
                    t.starts_with("use ") || after_pub.is_some_and(|r| r.starts_with("use "));
                if item.is_none() && starts {
                    item = Some(String::new());
                }
                if let Some(acc) = item.as_mut() {
                    acc.push_str(t);
                    acc.push(' ');
                    if t.contains(';') {
                        out.push(std::mem::take(acc));
                        item = None;
                    }
                }
            }
            out
        }

        /// `word` as a whole identifier somewhere in `text`.
        fn word_in(text: &str, word: &str) -> bool {
            let boundary =
                |c: Option<char>| !c.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
            let mut from = 0usize;
            while let Some(at) = text[from..].find(word) {
                let abs = from + at;
                if boundary(text[..abs].chars().next_back())
                    && boundary(text[abs + word.len()..].chars().next())
                {
                    return true;
                }
                from = abs + word.len();
            }
            false
        }

        fn normalized(p: &Path) -> PathBuf {
            let mut out = PathBuf::new();
            for c in p.components() {
                match c {
                    std::path::Component::ParentDir => {
                        out.pop();
                    }
                    std::path::Component::CurDir => {}
                    other => out.push(other.as_os_str()),
                }
            }
            out
        }
    }

    /// The other half of that boundary: no code a recipe check runs asks
    /// td-builder for a host-only verb or applet, so none reaches a host-only
    /// module through the dispatch without naming it. No file under the
    /// evaluator or the engine crate, of any kind (a recipe embeds `.mk`,
    /// `.kaem` and table files), and no builder engine file but the dispatch
    /// itself, spells a hyphenated one as a token, in a literal, a shell
    /// string or a raw string alike; a Rust file's comments are dropped
    /// first. `engine_set.rs` is the list, `check_host.rs` forwards a request
    /// and `run_record.rs` names the verbs it records; none spawns one. The
    /// bare-word verbs
    /// (`check`, `ready`) are ordinary words and are held by the dispatch
    /// half alone.
    #[test]
    fn no_recipe_or_engine_source_spells_a_host_only_verb() {
        let root = repo_root();
        if !root.join("recipes/src").is_dir() {
            eprintln!("SKIP: no recipes tree (builder-only sandbox)");
            return;
        }
        let verbs: Vec<&str> = crate::engine_set::HOST_ONLY_VERBS
            .iter()
            .copied()
            .filter(|v| v.contains('-'))
            .collect();
        assert!(verbs.len() >= 9, "{verbs:?}");
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else {
                    out.push(path);
                }
            }
        }
        let mut files = Vec::new();
        for dir in ["recipes/src", "engine/src"] {
            walk(&root.join(dir), &mut files);
        }
        let src = root.join("builder/src");
        let mut builder = Vec::new();
        collect_rs_files(&src, &mut builder);
        let engine = builder.into_iter().filter(|f| {
            let rel = f.strip_prefix(&src).unwrap().to_str().unwrap();
            !crate::engine_set::is_host_only(rel)
                && !["main.rs", "engine_set.rs", "check_host.rs", "run_record.rs"].contains(&rel)
        });
        files.extend(engine);
        assert!(files.len() > 150, "{} files", files.len());
        let token = |c: char| c.is_alphanumeric() || c == '_' || c == '-';
        for f in &files {
            let Ok(text) = std::fs::read_to_string(f) else {
                continue;
            };
            let text = if f.extension().is_some_and(|e| e == "rs") {
                lex(&text)
            } else {
                text
            };
            for verb in &verbs {
                let spelled = text.match_indices(verb).any(|(at, _)| {
                    let before = text.get(..at).and_then(|b| b.chars().last());
                    let after = text.get(at + verb.len()..).and_then(|a| a.chars().next());
                    !before.is_some_and(token) && !after.is_some_and(token)
                });
                assert!(
                    !spelled,
                    "{} spells host-only verb {verb}: a check could run code the memo \
                     key does not see",
                    f.display()
                );
            }
        }
    }

    /// Byte ranges of every bracket group, STRING-AWARE: a `[` or `]` inside a
    /// string literal is data, and counting it would desynchronise the depth
    /// and hand back a span belonging to a different argv.
    fn bracket_spans(text: &str) -> Vec<(usize, usize)> {
        let mut spans = Vec::new();
        let mut stack: Vec<usize> = Vec::new();
        let mut in_str = false;
        let mut esc = false;
        for (i, c) in text.char_indices() {
            if in_str {
                match c {
                    _ if esc => esc = false,
                    '\\' => esc = true,
                    '"' => in_str = false,
                    _ => {}
                }
                continue;
            }
            match c {
                '"' => in_str = true,
                '[' => stack.push(i),
                ']' => {
                    if let Some(s) = stack.pop() {
                        spans.push((s, i.saturating_add(1)));
                    }
                }
                _ => {}
            }
        }
        spans
    }

    /// The string literal containing byte `at`, if any — the fallback span for
    /// a COMBINED command string (`run_shell(root, "git diff --name-only")`),
    /// which is in no argv literal at all and would otherwise be invisible.
    fn string_span(text: &str, at: usize) -> Option<(usize, usize)> {
        let mut in_str = false;
        let mut esc = false;
        let mut start = 0usize;
        for (i, c) in text.char_indices() {
            if in_str {
                match c {
                    _ if esc => esc = false,
                    '\\' => esc = true,
                    '"' => {
                        in_str = false;
                        if start <= at && at < i {
                            return Some((start, i));
                        }
                    }
                    _ => {}
                }
                continue;
            }
            if c == '"' {
                in_str = true;
                start = i.saturating_add(1);
            }
        }
        None
    }

    /// The first place in `text` that asks git for `--name-only` without
    /// `--no-renames` alongside it.
    ///
    /// The span is the smallest enclosing bracket group, or failing that the
    /// enclosing string literal. Anything with neither yields an empty span and
    /// so reds: a builder chain of `.arg(...)` calls cannot be judged by reading,
    /// and refusing is the fail-safe direction.
    ///
    /// WHICH of the two it is travels with it, because that is what says how
    /// the span is split into arguments — see `passes_no_renames`. An empty
    /// span is neither and reds whatever it is told.
    ///
    /// The LITERAL holding the needle is what decides, rather than whether a
    /// bracket group encloses it. A string that is EXACTLY `--name-only` is
    /// one element of an argv, and the span to judge is the argv around it; a
    /// string holding more is a command LINE, and the only way a command line
    /// travels as one argument is through a shell. Preferring the bracket
    /// group made `vec!["git diff --no-renames --name-only"]` a false red —
    /// no such site exists today, and a false red here stops the whole gate.
    fn bare_name_only(text: &str) -> Option<String> {
        const NEEDLE: &str = "--name-only";
        let spans = bracket_spans(text);
        let mut from = 0usize;
        while let Some(rel) = text.get(from..).and_then(|t| t.find(NEEDLE)) {
            let at = from.saturating_add(rel);
            let held = string_span(text, at);
            let literal = held.and_then(|(s, e)| text.get(s..e).map(|t| (t, s)));
            let (span, shell) = match literal {
                // A command LINE is a string holding more than the flag AND
                // naming the program that reads it. Without that second half
                // an argv ELEMENT holding two flags — `["diff", "--name-only
                // --no-renames"]` — read as a shell line and passed, where git
                // gets one argument it rejects; review measured it green.
                Some((held, s)) if held != NEEDLE && names_at_boundary(held, "git") => {
                    (held, Some(at.saturating_sub(s)))
                }
                _ => (
                    spans
                        .iter()
                        .copied()
                        .filter(|(s, e)| *s < at && at < *e)
                        .min_by_key(|(s, e)| e.saturating_sub(*s))
                        .and_then(|(s, e)| text.get(s..e))
                        .unwrap_or(""),
                    None,
                ),
            };
            if !passes_no_renames(span, shell) {
                return Some(span.split_whitespace().collect::<Vec<_>>().join(" "));
            }
            from = at.saturating_add(NEEDLE.len());
        }
        None
    }

    /// The span logic itself, on literals. Without this the whole mechanism is
    /// unpinned: `checked` below is counted with `contains`, never through
    /// `bare_name_only`, so a body that simply returned `None` would satisfy
    /// every other assertion in both crates forever.
    #[test]
    fn the_name_only_scan_reads_a_span_rather_than_a_file() {
        let bad = r#"g.run(&["diff", "--name-only"]);"#;
        let good = r#"g.run(&["diff", "--no-renames", "--name-only"]);"#;
        assert!(bare_name_only(bad).is_some(), "a bare argv must red");
        assert_eq!(bare_name_only(good), None, "a flagged argv must pass");
        // PER-ARGV, not per-file: a flagged query does not excuse a bare one
        // sitting beside it.
        assert!(
            bare_name_only(&format!("{good}\n{bad}")).is_some(),
            "a bare argv beside a flagged one must still red"
        );
        // The innermost group wins, so an outer array of argvs cannot lend its
        // flag to an inner one.
        let nested = r#"for a in [["diff", "--no-renames"], ["diff", "--name-only"]] {}"#;
        assert!(bare_name_only(nested).is_some(), "{nested}");
        // A COMBINED command string has no argv; the literal is the span.
        assert!(bare_name_only(r#"run_shell(root, "git diff --name-only")"#).is_some());
        assert_eq!(
            bare_name_only(r#"run_shell(root, "git diff --no-renames --name-only")"#),
            None
        );
        // A `//` inside a string is not a comment: the needle after it must
        // still be seen.
        let url = r#"g.run(&["-c", "url.https://x.insteadOf=y", "diff", "--name-only"]);"#;
        assert!(
            bare_name_only(&strip_comments(url)).is_some(),
            "a string containing // must not hide the query"
        );
        // …and a real comment IS stripped, or this file reds itself.
        assert_eq!(
            bare_name_only(&strip_comments("// mentions --name-only\n")),
            None
        );
        // A bracket inside a string must not desynchronise the span.
        let braced = r#"g.run(&["diff", "--no-renames", "--name-only", "--format=[x"]);"#;
        assert_eq!(bare_name_only(braced), None, "{braced}");
        // A BLOCK comment may not satisfy the rule: `--no-renames` written
        // there never reaches git, so the query beside it is bare.
        let blocked = "g.run(&[\"diff\", \"--name-only\", /* TODO: --no-renames */]);";
        assert!(
            bare_name_only(&strip_comments(blocked)).is_some(),
            "a commented --no-renames must not pass the query beside it"
        );
        // Block comments NEST, so the inner close may not end the outer one.
        let nested_block = "g.run(&[\"diff\", \"--name-only\", /* a /* b */ --no-renames */]);";
        assert!(
            bare_name_only(&strip_comments(nested_block)).is_some(),
            "{nested_block}"
        );
        // A char literal holding a QUOTE is neutralised rather than refused,
        // in BOTH spellings, since `'\"'` is the same literal. `lex` returning
        // one and the caller skipping that file is what review walked out
        // through, so the file is judged now and the literal means `'x'`.
        let read = lex;
        assert_eq!(read("let c = '\"';"), "let c = 'x';");
        assert_eq!(read("let c = '\\\"';"), "let c = 'x';");
        assert_eq!(read("let c = b'\\\"';"), "let c = b'x';");
        // …and the QUERY beside one is judged, which is the whole of the fix.
        // `strip_comments` answered the old escape and loses this query to the
        // `//` in a URL inside a literal spanning lines, so the file was
        // skipped whole. Five `builder/src` files carry that char literal.
        let hidden = "const C: char = '\"';\nrun_shell(root, \"git -c\nurl.https://x.insteadOf=y diff --name-only\");";
        assert!(!strip_comments(hidden).contains("--name-only"));
        assert!(bare_name_only(&read(hidden)).is_some(), "{hidden}");
        // …the same with the literal in an ARGV, and with the char literal
        // after the query rather than before it.
        let after = "const Q: &[&str] = &[\"diff\", \"--name-only\"];\nconst C: char = '\"';";
        assert!(bare_name_only(&read(after)).is_some(), "{after}");
        // A quote inside a COMMENT or a STRING is data `lex` has consumed by
        // then, so neither is rewritten and neither ends a literal.
        assert_eq!(read("let x = 1; // spelled '\"' here"), "let x = 1; ");
        assert_eq!(read("let s = \"a '\\\"' b\";"), "let s = \"a '\\\"' b\";");
        // A LIFETIME is left alone, which is what makes the rewrite safe to
        // do at all: `'` names one, and no lifetime's name starts with `\"`.
        assert_eq!(
            read("fn f<'a>(s: &'a str) -> &'a str { s }"),
            "fn f<'a>(s: &'a str) -> &'a str { s }"
        );
        // Everything else `lex` READS, and each of these was a silent PASS
        // under the quote toggle it replaced. A raw string holding a quote…
        let hashed = "let s = r#\"a \" b\"#; g.run(&[\"diff\", \"--name-only\"]);";
        assert!(bare_name_only(&read(hashed)).is_some(), "{hashed}");
        // …a hashless one ending in a backslash, which closes for rustc and
        // stayed open for the toggle…
        let trailing = "let s = r\"\\\"; g.run(&[\"-c\", \"url.https://x\", \
                        \"diff\", \"--name-only\"]);";
        assert!(bare_name_only(&read(trailing)).is_some(), "{trailing}");
        // …an ordinary literal SPANNING LINES, whose second line the per-line
        // toggle read as code and cut at the `//` in the URL…
        let spans_lines =
            "run_shell(root, \"git -c\nurl.https://x.insteadOf=y diff --name-only\");";
        assert!(!strip_comments(spans_lines).contains("--name-only"));
        assert!(
            bare_name_only(&read(spans_lines)).is_some(),
            "{spans_lines}"
        );
        let compliant = "run_shell(root, \"git -c\nurl.https://x diff --no-renames --name-only\");";
        assert_eq!(bare_name_only(&read(compliant)), None);
        // …and a SHEBANG, which is not Rust, may hold an unmatched quote, and
        // carried a string into the file under it. A BOM before it is not Rust
        // either and rustc takes it off FIRST, so the shebang is still one.
        let shebang = "#!/usr/bin/env \"ignored\nfn f() { g.run(&[\"-c\", \
                       \"url.https://x\", \"diff\", \"--name-only\"]); }";
        assert!(bare_name_only(&read(shebang)).is_some(), "{shebang}");
        let bom = format!("\u{feff}{shebang}");
        assert!(
            bare_name_only(&read(&bom)).is_some(),
            "a BOM hid the shebang"
        );
        // An inner attribute is not a shebang, and `#![forbid(unsafe_code)]`
        // opens most of this tree's files — nor is `#! [attr]`, which rustc
        // reads past the space.
        assert!(read("#![forbid(unsafe_code)]\nlet x = 1;").contains("forbid"));
        assert!(read("#! [forbid(unsafe_code)]\nlet x = 1;").contains("forbid"));
        // The shebang's NEWLINE survives, so a line number read off this output
        // is the file's own. Review removed the push and watched nothing red.
        assert_eq!(read("#!/bin/sh\nlet x = 1;"), "\nlet x = 1;");
        // Block comments NEST here too. Review deleted the depth arm and every
        // other assertion in this file stayed green: `strip_comments` had this
        // test and `lex` had none, which is how one gets a silent PASS.
        let nested = "g.run(&[\"diff\", \"--name-only\", /* a /* b */ --no-renames */]);";
        assert!(bare_name_only(&read(nested)).is_some(), "{}", read(nested));
        // …and `lex` must ASK `opens_raw` rather than merely have it. An `r`
        // ending an identifier opens nothing, so this text is unchanged.
        assert_eq!(read("let s = foor\"a\\b\";"), "let s = foor\"a\\b\";");
        // A raw string is rewritten as an ORDINARY one, because the span
        // helpers downstream are quote toggles: its content keeps its bytes
        // and gives them back a literal they can lex.
        assert_eq!(read("let s = r\"a\\b\";"), "let s = \"a\\\\b\";");
        assert_eq!(read("let s = r#\"a \" b\"#;"), "let s = \"a \\\" b\";");
        assert_eq!(read("let s = br\"x\";"), "let s = \"x\";");
        assert_eq!(read("let s = cr\"x\";"), "let s = \"x\";");
        // `fr` is not a prefix Rust HAS, and is read as one for the asymmetry
        // named where `opens_raw` takes it: nothing can write that spelling,
        // and reading it as an identifier plus an ordinary string cuts the
        // rest of the line. Review deleted both `'f'` arms and every other
        // assertion here stayed green.
        assert_eq!(read("let s = fr\"x\";"), "let s = \"x\";");
        let effed = "let s = fr\"\\\"; g.run(&[\"diff\", \"--name-only\"]);";
        assert!(bare_name_only(&read(effed)).is_some(), "{}", read(effed));
        // A RAW IDENTIFIER is not a raw string: rustc reads `r#r` as the
        // identifier `r`, so the `\"` below is an ordinary escape and not a
        // raw string's content. Reading it as one desynchronises the rest.
        let raw_ident = "let _ = sink!(r#r\"\\\"\"); g.run(&[\"diff\", \"--name-only\"]);";
        assert_eq!(
            read(raw_ident),
            "let _ = sink!(r#r\"\\\"\"); g.run(&[\"diff\", \"--name-only\"]);"
        );
        assert!(bare_name_only(&read(raw_ident)).is_some(), "{raw_ident}");
        // `r` ending an IDENTIFIER opens nothing, and neither does one inside
        // a string. Two rounds of review wrote the second as `"other"` and as
        // `"-r"` followed by a comment ending in an escaped quote, and watched
        // a heuristic refuse the whole file for it.
        assert_eq!(
            read("let s = \"-r\"; // spell a quote as \\\""),
            "let s = \"-r\"; "
        );
        let prefixed: Vec<char> = "let s = br\"x\";".chars().collect();
        assert!(
            opens_raw(&prefixed, 9),
            "`b` is the prefix, not the boundary"
        );
        let ident: Vec<char> = "let s = foor\"x\";".chars().collect();
        assert!(
            !opens_raw(&ident, 11),
            "an `r` ending an identifier opens nothing"
        );
        // The flag must be an ARGUMENT, not any occurrence in the span.
        let faked = r#"g.run(&["diff", "--format=--no-renames", "--name-only"]);"#;
        assert!(
            bare_name_only(faked).is_some(),
            "a flag named inside another must not pass"
        );
        // …and an ESCAPED quote is not the boundary that would make it one.
        // `lex` writes those, rewriting a raw string's inner quote, so a
        // single argument holding the flag's spelling must not read as two.
        let inner = "g.run(&[\"diff\", r#\"--output=x\"--no-renames\"#, \"--name-only\"]);";
        assert!(
            bare_name_only(&read(inner)).is_some(),
            "an escaped quote is content, not an argument boundary: {}",
            read(inner)
        );
        // A char literal holding a BRACKET is data too, and `bracket_spans`
        // counts brackets — so the span judged would be a different argv.
        let bracketed = "g.run(&[arg(']'), \"--name-only\", arg('[')]);";
        assert_eq!(
            read(bracketed),
            "g.run(&[arg('x'), \"--name-only\", arg('x')]);"
        );
        assert!(bare_name_only(&read(bracketed)).is_some(), "{bracketed}");
        // WHITESPACE splits a shell string and not an argv literal. The flag
        // inside one argument is passed to git as part of that argument, so
        // the query beside it is bare — including in the form git ACCEPTS,
        // where the value of `-c` may hold spaces and the run really does
        // detect renames.
        let inline = r#"g.run(&["diff", "ignored --no-renames", "--name-only"]);"#;
        assert!(bare_name_only(inline).is_some(), "{inline}");
        let config = r#"g.run(&["-c", "core.pager=x --no-renames", "diff", "--name-only"]);"#;
        assert!(bare_name_only(config).is_some(), "{config}");
        // …while the shell form, which is what the whitespace split exists
        // for, still passes: there the shell is what splits the string.
        assert_eq!(
            bare_name_only(r#"run_shell(root, "git diff --no-renames --name-only")"#),
            None
        );
        // A SHELL QUOTE is not a word boundary the way whitespace is, and the
        // two directions of that are a pair. `core.pager='--no-renames'` is
        // one word sh hands git as a config VALUE — the quotes vanish and
        // the flag is never passed…
        let quoted = "run_shell(root, \"git -c core.pager='--no-renames' diff --name-only\")";
        assert!(bare_name_only(quoted).is_some(), "{quoted}");
        // …while a quote with WHITESPACE before it delimits a word whose
        // content is exactly the flag, escaped here because Rust's own
        // literal needs it. git gets `--no-renames`, so this must pass.
        let escaped = "run_shell(root, \"git diff \\\"--no-renames\\\" --name-only\")";
        assert_eq!(bare_name_only(escaped), None, "{escaped}");
        // …and a quoted word holding MORE than the flag is that same config
        // value with the quotes moved, which a whitespace split alone reads
        // as the flag. Review wrote it green against the simpler rule.
        let inside = "run_shell(root, \"git -c core.pager='x --no-renames' diff --name-only\")";
        assert!(bare_name_only(inside).is_some(), "{inside}");
        // A command STRING inside a bracket group is judged by the string it
        // is, not by the group around it: the literal holding the needle is
        // the whole command, so the shell splits it. This was a false red.
        let vectored = r#"let cmds = vec!["git diff --no-renames --name-only"];"#;
        assert_eq!(bare_name_only(vectored), None, "{vectored}");
        // …while a literal that IS the flag is one element of an argv, so the
        // argv around it is the span even though both sit in brackets.
        let element = r#"let cmds = vec![["diff", "ignored --no-renames", "--name-only"]];"#;
        assert!(bare_name_only(element).is_some(), "{element}");
        // A char literal is recognised WHOLE, so its closing quote is never
        // read as an opening one. Matching fixed SPELLINGS instead deleted a
        // bracket here, which can close an argv span early and let a bare
        // query inherit a neighbour's flag.
        assert_eq!(lex("let c = 'a'['b'];"), "let c = 'x'['x'];");
        assert_eq!(lex("let q = '\\'';"), "let q = 'x';");
        assert_eq!(lex("let n = '\\u{7d}';"), "let n = 'x';");
        // …while a lifetime is not a literal, whatever follows it: the two
        // spellings share a sigil and only lookahead tells them apart.
        let borrows = "fn f<'a>(x: &'a str) -> &'a str { x }";
        assert_eq!(lex(borrows), borrows);
        // rustc skips COMMENTS as well as whitespace before deciding a `#!`
        // opened an inner attribute, so one that spans lines is not a shebang
        // and its content is not code. Cutting only its first line left the
        // rest to be read as code, quote and all.
        assert_eq!(
            lex("#!/*\n\"\n*/[allow(x)]\nq();"),
            "#!\n\n[allow(x)]\nq();"
        );
        // A flag in ANOTHER command of the same string is not this query's:
        // both of these pass git a flag on a query that is not the one asking
        // for `--name-only`, and judging the whole string read that as
        // compliance.
        let sequenced = "run_shell(root, \"git diff --name-only; git log --no-renames\")";
        assert!(bare_name_only(sequenced).is_some(), "{sequenced}");
        let substituted = "run_shell(root, \"git diff --name-only $(true --no-renames )\")";
        assert!(bare_name_only(substituted).is_some(), "{substituted}");
        // …while a separator inside quotes divides nothing.
        let quoted_semi =
            "run_shell(root, \"git -c core.pager='a;b' diff --no-renames --name-only\")";
        assert_eq!(bare_name_only(quoted_semi), None, "{quoted_semi}");
        // An argv ELEMENT holding two flags is not a command line: git gets
        // one argument it rejects. A literal is judged as shell only if it
        // NAMES the program that would split it.
        let two_in_one = r#"g.run(&["diff", "--name-only --no-renames"]);"#;
        assert!(bare_name_only(two_in_one).is_some(), "{two_in_one}");
        // `--` ends git's options, so what follows names a file rather than
        // asking for anything.
        let after_ddash = r#"g.run(&["diff", "--name-only", "--", "--no-renames"]);"#;
        assert!(bare_name_only(after_ddash).is_some(), "{after_ddash}");
        // …and a literal inside a NESTED expression is not an argument: this
        // one builds one config value git accepts, and the flag never reaches
        // it as an option.
        let nested =
            r#"g.run(&["-c", concat!("core.pager=x ", "--no-renames"), "diff", "--name-only"]);"#;
        assert!(bare_name_only(nested).is_some(), "{nested}");
        // A `#` beginning a word opens a sh comment, so the flag after one
        // is never passed. This was a silent pass.
        let hidden_flag = "run_shell(root, \"git diff --name-only # --no-renames\")";
        assert!(bare_name_only(hidden_flag).is_some(), "{hidden_flag}");
        // …and mid-word it is an ordinary character, so the flag beyond it
        // still counts. Reading every `#` as a comment would false-red here.
        let hashed = "run_shell(root, \"git diff --pretty=a#b --no-renames --name-only\")";
        assert_eq!(bare_name_only(hashed), None, "{hashed}");
        // The SHIPPED half is told from the test half by a marker that must
        // occur once, and the module is CUT OUT rather than truncated at:
        // `td-sh.rs` really does declare an item below its tests, and
        // truncating left that item unjudged with the `checked > 0` control
        // still satisfied by the other files.
        let owned = |s: &str| Some(s.to_string());
        assert_eq!(shipped_half("let x = 1;"), owned("let x = 1;"));
        let split = format!("shipped();\n{TEST_MOD} {{ let s = \"}}\"; }}");
        assert_eq!(shipped_half(&split), owned("shipped();\n"));
        assert_eq!(
            shipped_half(&format!("{split}\nbelow();")),
            owned("shipped();\n\nbelow();")
        );
        assert_eq!(shipped_half(&format!("{split}\n{TEST_MOD} {{}}")), None);
        // A marker inside a STRING is data: `lex` has already taken the
        // comments, so blanking the strings leaves nothing that can spell one
        // without being code. Both of these used to cut the file short.
        let quoted = format!("let s = \"{TEST_MOD} {{}}\";\nshipped();");
        assert_eq!(shipped_half(&quoted), owned(&quoted));
        let commented = lex(&format!("/* {TEST_MOD} {{}} */\nshipped();"));
        // Two newlines: the comment's own survives, as it must for a line
        // number read off this output to be the file's.
        assert_eq!(shipped_half(&commented), owned("\n\nshipped();"));
        // …and an unterminated module refuses rather than cutting to the end.
        assert_eq!(shipped_half(&format!("shipped();\n{TEST_MOD} {{")), None);
        assert_eq!(shipped_half(&format!("shipped();\n{TEST_MOD};")), None);
    }

    /// `--name-only` reports only the DESTINATION of a detected rename, so any
    /// decision made from its output silently stops seeing the source half of
    /// a `git mv`, as a check selection that missed the deletion a rename left
    /// behind did.
    ///
    /// This is the rule. Every `--name-only` in shipped code carries
    /// `--no-renames` in the same span; a site that genuinely wants rename
    /// detection reds here and says so in its landing.
    ///
    /// Shipped half only, and split at the TEST MODULE rather than at the
    /// first `#[cfg(test)]`: that attribute also gates single items —
    /// `builder/src/main.rs` has one on a `mod` DECLARATION at line 30 — and
    /// splitting there discarded the other 13 000 lines of that file while the
    /// count below stayed satisfied by other files.
    #[test]
    fn no_shipped_name_only_query_lets_git_detect_renames() {
        let mut sources = Vec::new();
        collect_rs_files(&repo_root().join("builder/src"), &mut sources);
        assert!(!sources.is_empty(), "no sources to scan");
        let mut checked = 0usize;
        for f in &sources {
            let raw = std::fs::read_to_string(f).unwrap();
            // ONE pass, and one that always answers: `lex` reads every file,
            // so there is no branch here that declines to judge one. The
            // branch there used to be is what review walked out through — a
            // refusal answered by `strip_comments`, which cannot see a query
            // its per-line toggle has lost.
            //
            // Lex BEFORE splitting, which is the order the split needs rather
            // than a tidying: `shipped_half` reads the marker and the braces
            // as CODE, and only after this pass is a `"…"` in the file
            // guaranteed to be a string and a `//` guaranteed to be gone.
            let lexed = lex(&raw);
            let Some(shipped) = shipped_half(&lexed) else {
                panic!(
                    "{f:?} does not carry exactly one whole test module, so \
                     the shipped half cannot be told from the test half"
                )
            };
            if !shipped.contains("--name-only") {
                continue;
            }
            checked = checked.saturating_add(shipped.matches("--name-only").count());
            assert_eq!(
                bare_name_only(&shipped),
                None,
                "{f:?} asks git for --name-only without --no-renames"
            );
        }
        // POSITIVE CONTROL over ARGVS, not files: a scan that reached no query
        // would pass this crate however its git commands were written.
        //
        // Pinned to the NUMBER rather than to "more than none", which is what
        // four of this commit's own arguments turn on: every silent skip
        // above was invisible because the other files kept `checked > 0`
        // satisfied. A count says which, and the cost of pinning it is one
        // line whenever a query is added or removed — the same cost every
        // other pinned count in this tree has, and the same reason.
        assert_eq!(
            checked, 5,
            "{checked} shipped --name-only queries were read, not 5 — a query \
             that stopped being read looks exactly like one that was deleted"
        );
        // …and main.rs specifically, which the old split reduced to 30 lines.
        let main = strip_comments(
            &std::fs::read_to_string(repo_root().join("builder/src/main.rs")).unwrap(),
        );
        let shipped = match main.find(TEST_MOD) {
            Some(at) => main.get(..at).unwrap_or_default(),
            None => main.as_str(),
        };
        assert!(
            shipped.lines().count() > 1000,
            "main.rs scanned as {} lines — the split is truncating it again",
            shipped.lines().count()
        );
    }

    /// Every tracked Rust file is under a format root, which is what lets the
    /// check run at all.
    #[test]
    fn every_tracked_rust_file_is_under_a_format_root() {
        let root = repo_root();
        let Ok(roots) = format_roots(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let Ok(files) = tracked_rust_files(&root) else {
            eprintln!("SKIP: no git checkout");
            return;
        };
        assert!(files.len() > 900, "{} files", files.len());
        let groups = group_by_root(&files, &roots).unwrap();
        assert_eq!(
            groups.iter().map(|(_, _, f)| f.len()).sum::<usize>(),
            files.len()
        );
    }

    /// A file belongs to the root that holds it, whole path segment, and a
    /// file no root holds is refused by name.
    #[test]
    fn format_groups_follow_path_segments_and_refuse_strays() {
        let roots = [
            ("builder".to_string(), "2021".to_string()),
            ("td-sh".to_string(), "2018".to_string()),
        ];
        let files = ["builder/src/a.rs".to_string(), "td-sh/.x/y.rs".to_string()];
        let groups = group_by_root(&files, &roots).unwrap();
        assert_eq!(
            groups,
            [
                (
                    "builder".to_string(),
                    "2021".to_string(),
                    vec!["builder/src/a.rs".to_string()]
                ),
                (
                    "td-sh".to_string(),
                    "2018".to_string(),
                    vec!["td-sh/.x/y.rs".to_string()]
                ),
            ]
        );
        for stray in ["td-shell/src/main.rs", "extra/lib.rs", "main.rs"] {
            let err = group_by_root(&[stray.to_string()], &roots).unwrap_err();
            assert!(err.starts_with(stray), "{err}");
        }
    }

    #[test]
    fn a_manifest_edition_is_read_from_its_package_table_only() {
        let edition = |text: &str| manifest_edition(text);
        assert_eq!(
            edition("[package]\nname = \"x\"\nedition = \"2021\"\n").as_deref(),
            Ok("2021")
        );
        assert_eq!(
            edition("[package]\nedition = '2018' # old\n").as_deref(),
            Ok("2018")
        );
        assert_eq!(
            edition("[package.metadata.x]\nedition = \"1999\"\n[package]\nedition = \"2021\"\n")
                .as_deref(),
            Ok("2021")
        );
        assert!(edition("[package]\nedition.workspace = true\n").is_err());
        assert!(edition("[package]\nedition = \"next\"\n").is_err());
        assert!(edition("[dependencies]\nedition = \"2021\"\n").is_err());
        assert!(edition("[package]\nname = \"x\"\n").is_err());
    }

    /// The roots' rustfmt checks run side by side, and the verdict still
    /// names exactly the drifted roots in root order, whatever order they
    /// finish in, at any width; `write` fixes what `--check` refused.
    #[test]
    fn parallel_rustfmt_names_every_drifted_root_in_order() {
        let probe = Command::new("rustfmt").arg("--version").output();
        if !probe.is_ok_and(|out| out.status.success()) {
            eprintln!("SKIP: no rustfmt on PATH");
            return;
        }
        let dir = crate::test_temp::TempDir::new("td-fmt-roots").unwrap();
        let root = dir.join("fixture");
        let tidy = "fn main() {}\n";
        let messy = "fn  main( ){ }\n";
        let mut groups = Vec::new();
        for (name, body) in [("a", messy), ("b", tidy), ("c", messy), ("d", tidy)] {
            std::fs::create_dir_all(root.join(name)).unwrap();
            let file = format!("{name}/m.rs");
            std::fs::write(root.join(&file), body).unwrap();
            groups.push((name.to_string(), "2021".to_string(), vec![file]));
        }
        for width in [0, 1, 2, 9] {
            let err = rustfmt_roots(&root, &groups, false, width).unwrap_err();
            assert!(err.starts_with("not rustfmt-formatted: a, c;"), "{err}");
        }
        rustfmt_roots(&root, &groups, true, 1).unwrap();
        rustfmt_roots(&root, &groups, false, 2).unwrap();
        assert_eq!(std::fs::read_to_string(root.join("c/m.rs")).unwrap(), tidy);
        assert_eq!(rustfmt_roots(&root, &[], false, 0), Ok(()));
        assert!(format_width(0) >= 1 && format_width(3) <= 3);
    }

    #[test]
    fn every_format_root_is_on_edition_2021() {
        let Ok(roots) = format_roots(&repo_root()) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        for (dir, edition) in roots {
            assert_eq!(edition, "2021", "{dir}");
        }
    }

    #[test]
    fn gate_commands_reserve_once_and_quote_the_whole_executable() {
        let path = Path::new("/tools/td builder");
        let cases = [
            (false, "'/tools/td builder' gate-crates fmt --all"),
            (true, "'/tools/td builder' gate-crates net-test"),
        ];
        for (net, expected) in cases {
            assert!(render_gate_command(&allocation::Alloc::new(0), path, net)
                .unwrap_err()
                .is_empty());
            assert_eq!(
                render_gate_command(&allocation::Alloc::new(1), path, net).unwrap(),
                expected
            );
        }
        use std::os::unix::ffi::OsStrExt;
        for path in [
            Path::new("/invalid/it's"),
            Path::new(std::ffi::OsStr::from_bytes(b"/\xff")),
        ] {
            assert!(render_gate_command(&allocation::Alloc::new(0), path, true)
                .unwrap_err()
                .is_empty());
            assert!(render_gate_command(&allocation::Alloc::new(1), path, true)
                .unwrap_err()
                .contains("shell-quoted"));
        }
    }

    #[test]
    fn forge_live_cargo_forwards_before_exit_and_checks_passes() -> std::io::Result<()> {
        let root = crate::test_temp::TempDir::new("forge-live-cargo")?;
        let path = root.join("out");
        let mut log = std::fs::File::create(&path)?;
        let mut command = Command::new("sh");
        // The child needs the partial line in the caller's log to proceed.
        command.current_dir(&root).args([
            "-c",
            "exec 2>&1; printf before >&2; for i in 1 2 3 4 5 6 7 8 9 10; do \
             if test -s out; then printf '\\ntest result: ok. 1 passed; 0 failed\\n'; exit 0; fi; \
             sleep 0.2; done; exit 3",
        ]);
        let admission = allocation::Alloc::UNLIMITED;
        let output = crate::host_bin::live_cargo(&admission, &mut command, &mut log, true)?;
        assert!(output.status.success());
        assert_eq!(
            std::fs::read(&path)?,
            b"before\ntest result: ok. 1 passed; 0 failed\n"
        );
        assert_eq!(
            crate::host_bin::preflight_status(crate::host_bin::WORKSPACE_TESTS, 0, &output.stdout),
            0
        );
        let mut command = Command::new("sh");
        command.args(["-c", "echo 'test result: ok. 0 passed; 0 failed'"]);
        let output = crate::host_bin::live_cargo(&admission, &mut command, &mut log, true)?;
        assert!(output.status.success());
        assert_eq!(
            crate::host_bin::preflight_status(crate::host_bin::WORKSPACE_TESTS, 0, &output.stdout),
            1
        );
        let mut command = Command::new("sh");
        command.args(["-c", "echo tail; exit 7"]);
        let output =
            crate::host_bin::live_cargo(&allocation::Alloc::new(0), &mut command, &mut log, false)?;
        assert_eq!(output.status.code(), Some(7));
        assert!(output.stdout.is_empty());
        assert!(std::fs::read(path)?.ends_with(b"tail\n"));
        // A failure's output is its end, and names its compile time once.
        for lines in [1, 9000] {
            command = Command::new("sh");
            command.args([
                "-c",
                "echo 'Finished `test` profile in 2s'; i=0; \
                 while [ $i -lt $0 ]; do echo line $i; i=$((i+1)); done; exit 7",
                &lines.to_string(),
            ]);
            let output =
                crate::host_bin::live_cargo(&admission, &mut command, &mut log, false)?.stdout;
            assert!(output.ends_with(format!("line {}\n", lines - 1).as_bytes()));
            assert!(output.len() < 4 * crate::host_bin::LAST_OUTPUT);
            assert_eq!(
                crate::forge_manifest::cargo_compile_millis(&output),
                Some(2000)
            );
        }
        // So it does where a test prints words like Cargo's, and where only the
        // later one of two such lines is in the end.
        for (last, millis) in [
            ("a test: Finished `x` in 9s", 2000),
            ("Finished `x`", 2000),
            ("Finished `test` profile in 3s", 5000),
        ] {
            command = Command::new("sh");
            command.args([
                "-c",
                "echo 'Finished `test` profile in 2s'; i=0; \
                 while [ $i -lt 9000 ]; do echo line $i; i=$((i+1)); done; echo \"$0\"; exit 7",
                last,
            ]);
            let output =
                crate::host_bin::live_cargo(&admission, &mut command, &mut log, false)?.stdout;
            assert!(output.ends_with(format!("{last}\n").as_bytes()));
            assert_eq!(
                crate::forge_manifest::cargo_compile_millis(&output),
                Some(millis),
                "{last}"
            );
        }
        let mut command = Command::new("sh");
        command.args(["-c", "echo tail; exit 7"]);
        let failure =
            crate::host_bin::live_cargo(&allocation::Alloc::new(0), &mut command, &mut log, true);
        assert!(failure.is_err_and(|e| e.kind() == std::io::ErrorKind::OutOfMemory));
        let mut full = std::fs::OpenOptions::new().write(true).open("/dev/full")?;
        assert!(crate::host_bin::live_cargo(&admission, &mut command, &mut full, false).is_err());
        Ok(())
    }

    #[test]
    fn forge_live_cargo_groups_stream_once_only_when_enabled() -> std::io::Result<()> {
        const CHILD: &str = "TD_TEST_FORGE_LOG_GROUP";
        if std::env::var_os(CHILD).is_some() {
            let root = crate::test_temp::TempDir::new("forge-live-group")?;
            let cmd = "echo first; echo second >&2; exit 7";
            crate::forge_manifest::reset(&root)?;
            assert_eq!(run_cargo_groups_with(&root, &[cmd.into()], false, None), 7);
            // Live or not, the manifest gets what the command wrote last.
            let said = std::fs::read_to_string(root.join(".td-build-cache/forge-manifest-said"))?;
            assert_eq!(said, format!("said\tcargo\t{cmd}\tfirst\\nsecond\\n\n"));
            return Ok(());
        }
        for mode in ["0", "1"] {
            let output = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "affected::tests::forge_live_cargo_groups_stream_once_only_when_enabled",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .env("TD_CHECK_FORGE_LIVE_LOG", mode)
                .env(td_engine::exit::CHECK_FORGE_ENV, "1")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            let log = String::from_utf8_lossy(&output.stdout);
            let body = "\nfirst\nsecond\n";
            assert_eq!(log.matches(body).count(), 1, "{log}");
            let before = log.split(body).next().unwrap_or_default();
            assert_eq!(before.contains("s) ====="), mode == "0", "{log}");
            assert!(log.contains("FAIL (exit 7)"), "{log}");
        }
        Ok(())
    }

    #[test]
    fn cargo_status_rejects_vacuous_tests_and_propagates_failures() {
        let workspace = "cargo test --frozen --workspace";
        let pass = b"test result: ok. 1 passed; 0 failed";
        assert_eq!(crate::host_bin::preflight_status(workspace, 0, pass), 0);
        assert_eq!(crate::host_bin::preflight_status(workspace, 69, pass), 69);
        assert_eq!(crate::host_bin::preflight_status(workspace, 1, pass), 1);
        assert_eq!(
            crate::host_bin::preflight_status(workspace, 0, b"test result: ok. 0 passed; 0 failed"),
            1
        );
        assert_eq!(crate::host_bin::preflight_status(workspace, 0, b""), 1);
        assert_eq!(crate::host_bin::preflight_status("cargo clippy", 0, b""), 0);
    }

    #[test]
    fn mixed_preflights_format_once_before_network_tests() {
        let root = repo_root();
        for paths in [
            &["engine/src/embed_scan.rs"][..],
            &["td-url/src/lib.rs"],
            &["net/src/main.rs", "td-std/src/lib.rs"],
            &["td-std/src/lib.rs", "net/src/main.rs"],
        ] {
            let changed: Vec<_> = paths.iter().map(|p| p.to_string()).collect();
            let sel = compute_selection(&root, &changed);
            let commands = cargo_test_cmds(&root, &changed).unwrap();
            if paths == ["td-url/src/lib.rs"] {
                assert!(commands.len() < gate_cmds().len());
            }
            assert_eq!(
                commands.iter().filter(|cmd| is_format_check(cmd)).count(),
                1
            );
            let header = Header {
                all: false,
                explicit: true,
                base: "origin/main",
                merge_base: "",
            };
            let output = format_output(
                &allocation::Alloc::UNLIMITED,
                None,
                &root,
                &header,
                &changed,
                &sel,
                false,
            );
            let (before, after) = output
                .split_once("td-builder gate-crates net-test")
                .unwrap();
            assert_eq!(before.matches("rustfmt --check").count(), 1, "{paths:?}");
            assert!(!output.contains("gate-crates fmt --all"), "{paths:?}");
            assert!(!after.contains("gate-crates net-test"));
        }
    }

    #[test]
    fn every_tracked_file_selects_every_check() {
        let root = repo_root();
        let changed = git_lines_checked(&root, &["ls-files"]).unwrap();
        let sel = compute_selection(&root, &changed);
        assert!(runs_recipe_checks(&sel.targets));
        assert_eq!(check_scope(&root, &changed, &sel.targets), None);
        let commands = cargo_test_cmds(&root, &changed).unwrap();
        assert!(commands.len() >= gate_cmds().len());
    }

    #[test]
    fn formatting_has_no_manifest_even_when_the_binary_path_names_one() {
        let fmt = render_gate_command(
            &allocation::Alloc::UNLIMITED,
            Path::new("/tools/--manifest-path td-dua/td-builder"),
            false,
        )
        .unwrap();
        assert_eq!(cmd_manifest_crate(&fmt), None);
        assert_eq!(
            cmd_manifest_crate("'/tools/--manifest-path td-dua/td-builder' no-std --manifest-path td-js/Cargo.toml"),
            Some("td-js")
        );
    }

    /// A network-only selection still checks the entire repository.
    #[test]
    fn the_format_check_runs_first_and_host_side_only() {
        let root = repo_root();
        let cmds = gate_cmds();
        let fmt = gate_command(&allocation::Alloc::UNLIMITED, false).unwrap();
        assert_eq!(cmds.first(), Some(&fmt));
        assert_eq!(cmds.iter().filter(|c| **c == fmt).count(), 1);
        let net = compute_selection(&root, &["net/src/main.rs".into()]);
        assert!(net.preflight_steps().eq(["format", "net-test"]));
        let network = gate_command(&allocation::Alloc::UNLIMITED, true).unwrap();
        assert_eq!(
            network,
            fmt.replace("' gate-crates fmt --all", "' gate-crates net-test")
        );
    }

    /// The format check runs as a group of its own, beside the workspace's
    /// rather than ahead of it: a group stops at its first failure.
    #[test]
    fn the_format_check_is_a_cargo_group_of_its_own() {
        let root = repo_root();
        let Ok(cmds) = super::cargo_test_cmds_all(&allocation::Alloc::UNLIMITED, &root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let fmt = cmds
            .iter()
            .find(|c| c.action == CargoAction::Format)
            .unwrap();
        let key = fmt.group_key();
        assert!(key.is_some());
        assert!(cmds
            .iter()
            .filter(|c| *c != fmt)
            .all(|c| c.group_key() != key));
        assert!(cmds
            .iter()
            .any(|c| c.group_key().is_none() && c.line == crate::host_bin::WORKSPACE_TESTS));
        assert!(cmds.iter().any(|c| c.group_key() == Some("td-sh")));
        // Every no_std check runs in one group, with one probe.
        let no_std = |c: &&CargoLeg| c.action == CargoAction::NoStd;
        assert!(cmds.iter().filter(no_std).count() > 1);
        assert!(cmds
            .iter()
            .all(|c| (c.group_key() == Some("(no-std)")) == no_std(&c)));
    }

    #[test]
    fn both_crypto_legs_require_the_offline_wrapper() {
        let root = repo_root();
        {
            let commands = cargo_test_cmds_all(&root).unwrap();
            for &name in crate::crypto_policy::ADMITTED {
                for action in ["test", "clippy"] {
                    let selected: Vec<_> = commands
                        .iter()
                        .filter(|cmd| {
                            cmd_manifest_crate(cmd) == Some(name)
                                && cargo_driver(cmd, &format!("cargo {action}"))
                        })
                        .collect();
                    assert_eq!(selected.len(), 1);
                    assert!(selected
                        .first()
                        .unwrap()
                        .contains(&format!(" gate-crates crypto-cargo {action} ")));
                }
            }
        }
    }

    #[test]
    fn private_ssh_policy_edits_do_not_select_mail_or_ui_suites() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        // td-ssh-interop mounts the policy to hold it against the real td-sshd.
        const WITH_DRIVER: &[&str] = &["td-firstboot", "td-ssh-interop"];
        for (changed, wanted) in [
            (vec!["td-firstboot/src/ssh_policy.rs"], WITH_DRIVER),
            (vec!["td-firstboot/src/main.rs"], &["td-firstboot"][..]),
            (
                vec![
                    "td-firstboot/src/ssh_policy.rs",
                    "td-firstboot/src/main.rs",
                    "td-login/TOKEN-LOGIN.md",
                    "recipes/src/recipes/system-x86-64.rs",
                    "recipes/src/recipes/td-ssh-test.rs",
                ],
                WITH_DRIVER,
            ),
        ] {
            let paths: Vec<String> = changed.iter().map(|p| p.to_string()).collect();
            let cmds = cargo_test_cmds(&root, &paths).unwrap();
            let mut selected: Vec<&str> =
                cmds.iter().filter_map(|c| cmd_manifest_crate(c)).collect();
            selected.sort_unstable();
            selected.dedup();
            assert_eq!(selected, wanted, "{paths:?}");
            assert!(cmds.iter().any(|c| c.contains("--workspace")));
        }
        let shared = cargo_test_cmds(&root, &["td-firstboot/src/hostname.rs".into()]).unwrap();
        assert!(shared
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-compositor")));
    }

    #[test]
    fn a_cycle_back_to_the_changed_crate_ends_and_keeps_its_dependents() {
        let root = crate::test_temp::TempDir::new("td-reader-scope-cycle").unwrap();
        for (name, source, dependency) in [
            ("td-aa", "include_str!(\"../../td-bb/src/lib.rs\");", ""),
            ("td-bb", "include_str!(\"../../td-aa/src/shared.rs\");", ""),
            ("td-cc", "include_str!(\"../../td-aa/src/private.rs\");", ""),
            (
                "td-dd",
                "fn main() {}",
                "[dependencies]\ntd-aa = { path = \"../td-aa\" }\n",
            ),
        ] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{dependency}"),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), source).unwrap();
        }
        for file in ["shared.rs", "private.rs", "other.rs"] {
            std::fs::write(root.join("td-aa/src").join(file), "fn value() {}\n").unwrap();
        }
        let selected = |path: &str| {
            let cmds = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            let mut names: Vec<String> = cmds
                .iter()
                .filter_map(|c| cmd_manifest_crate(c).map(str::to_string))
                .collect();
            names.sort();
            names.dedup();
            names
        };
        // td-cc embeds one file of td-aa, which reaches no changed one.
        assert_eq!(selected("td-aa/src/shared.rs"), ["td-aa", "td-bb", "td-dd"]);
        assert_eq!(selected("td-aa/src/other.rs"), ["td-aa", "td-dd"]);
        assert_eq!(
            selected("td-aa/Cargo.toml"),
            ["td-aa", "td-bb", "td-cc", "td-dd"]
        );
    }

    /// td-aa changes, td-bb embeds its `src/shared.rs` through
    /// `src/link.rs` and links nothing, td-ee embeds it in `src/other.rs`,
    /// which its `src/mid.rs` reads at run time, and td-cc has `source` with
    /// `dependency`. Whether a change to `td-aa/src/shared.rs`, with
    /// `also`, selects td-cc.
    fn second_hop_selects(link: &str, source: &str, dependency: &str, also: &[&str]) -> bool {
        let root = crate::test_temp::TempDir::new("td-reader-second-hop").unwrap();
        for (name, source, dependency) in [
            ("td-aa", "pub fn value() {}\n", ""),
            ("td-bb", "include_str!(\"link.rs\");\n", ""),
            ("td-ee", "#[path = \"mid.rs\"]\nmod mid;\n", ""),
            ("td-zz", "pub fn value() {}\n", ""),
            ("td-cc", source, dependency),
        ] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n{dependency}"),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), source).unwrap();
        }
        std::fs::write(root.join("td-aa/src/shared.rs"), "fn value() {}\n").unwrap();
        std::fs::write(root.join("td-bb/src/link.rs"), link).unwrap();
        std::fs::write(root.join("td-bb/src/plain.rs"), "fn value() {}\n").unwrap();
        let other = "include_str!(\"../../td-aa/src/shared.rs\");\n";
        std::fs::write(root.join("td-ee/src/other.rs"), other).unwrap();
        let mid = "fn f() { std::fs::read(\"../td-ee/src/other.rs\"); }\n";
        std::fs::write(root.join("td-ee/src/mid.rs"), mid).unwrap();
        let mut paths = vec!["td-aa/src/shared.rs".to_string()];
        paths.extend(also.iter().map(|p| p.to_string()));
        let cmds = cargo_test_cmds(&root, &paths).unwrap();
        let has = |name| cmds.iter().any(|c| cmd_manifest_crate(c) == Some(name));
        assert!(has("td-aa") && has("td-bb"), "{cmds:?}");
        has("td-cc")
    }

    #[test]
    fn a_reader_past_the_first_hop_is_selected_by_the_files_it_names() {
        const EMBEDS: &str = "include_str!(\"../../td-aa/src/shared.rs\");\n";
        const PLAIN: &str = "include_str!(\"../../td-bb/src/plain.rs\");\n";
        const LINK: &str = "include_str!(\"../../td-bb/src/link.rs\");\n";
        let dependency = "[dependencies]\ntd-bb = { path = \"../td-bb\" }\n";
        // The named file reaches the changed one, or does not.
        assert!(second_hop_selects(EMBEDS, LINK, "", &[]));
        assert!(!second_hop_selects(EMBEDS, PLAIN, "", &[]));
        // It finds the changed one, or its directory, at run time.
        for read in [
            "fn f() { std::fs::read(\"../td-aa/src/shared.rs\"); }\n",
            "fn f() { std::fs::read_dir(root.join(\"td-aa/src\")); }\n",
        ] {
            assert!(second_hop_selects(read, LINK, "", &[]), "{read}");
            assert!(!second_hop_selects(read, PLAIN, "", &[]), "{read}");
        }
        // The way leads through a third crate, read at run time by the
        // named file or by one that file embeds.
        for link in [
            "fn f() { std::fs::read(\"../td-ee/src/other.rs\"); }\n",
            "include_str!(\"../../td-ee/src/mid.rs\");\n",
        ] {
            assert!(second_hop_selects(link, LINK, "", &[]), "{link}");
        }
        // It links the affected crate, or reads its files at run time.
        assert!(second_hop_selects(EMBEDS, "fn f() {}\n", dependency, &[]));
        let runtime = "fn f() { std::fs::read(\"../td-bb/src/plain.rs\"); }\n";
        assert!(second_hop_selects(EMBEDS, runtime, "", &[]));
        // A changed path beyond source text, in any crate or the evaluator,
        // keeps the later hops whole; one that owes the workspace alone, or
        // an evaluator source no named file finds, does not.
        for path in [
            "td-aa/Cargo.toml",
            "td-aa/src/gone.rs",
            "td-zz/Cargo.toml",
            "td-zz/src/gone.rs",
            "recipes/src/bin/td_recipe_eval/gone.rs",
        ] {
            assert!(second_hop_selects(EMBEDS, PLAIN, "", &[path]), "{path}");
        }
        for path in ["builder/src/main.rs", "recipes/src/recipes/td-boot.rs"] {
            assert!(!second_hop_selects(EMBEDS, PLAIN, "", &[path]), "{path}");
        }
    }

    /// td-aa reads the evaluator in a file td-cc embeds. The evaluator's
    /// change reaches td-cc whether or not td-aa changes elsewhere too.
    #[test]
    fn a_crate_selected_from_outside_keeps_its_readers_when_it_changes_too() {
        let root = crate::test_temp::TempDir::new("td-reader-outside").unwrap();
        let reads = "fn f() { std::fs::read(\"../recipes/src/bin/td_recipe_eval/a.rs\"); }\n";
        for (path, text) in [
            ("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n"),
            ("td-aa/src/lib.rs", "include!(\"reads.rs\");\n"),
            ("td-aa/src/reads.rs", reads),
            ("td-aa/src/other.rs", "fn value() {}\n"),
            ("td-cc/Cargo.toml", "[package]\nname = \"td-cc\"\n"),
            (
                "td-cc/src/lib.rs",
                "include!(\"../../td-aa/src/reads.rs\");\n",
            ),
            ("recipes/src/bin/td_recipe_eval/a.rs", "fn value() {}\n"),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let roster = discover_gate_crates(&root).unwrap();
        let readers = vec![("td-aa".to_string(), vec!["td-cc".to_string()])];
        let closes = |changed: &[&str]| {
            let changed: Vec<String> = changed.iter().map(|p| p.to_string()).collect();
            let mut selected = vec!["td-aa".to_string()];
            close_over_changed_readers(
                &root,
                &roster,
                &mut selected,
                &readers,
                &mut Consumers::new(),
                &changed,
            )
            .unwrap();
            selected.iter().any(|s| s == "td-cc")
        };
        let own = "td-aa/src/other.rs";
        assert!(!closes(&[own]));
        for outside in [
            "recipes/src/bin/td_recipe_eval/a.rs",
            "recipes/src/bin/td_recipe_eval/gone.rs",
            "net/src/infra/syntax.rs",
        ] {
            assert!(closes(&[outside]), "{outside}");
            assert!(closes(&[own, outside]), "{outside}");
        }
    }

    /// td-secret's security-key code is private to it and td-pass, its one
    /// dependent; the compositor and what tests against it embed other files.
    #[test]
    fn private_secret_edits_do_not_select_the_desktop_suites() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        // One reader graph for both: it is most of a selection's time.
        let mut memo = ReaderGraphMemo::default();
        let mut commands = |path: &str| {
            let alloc = &allocation::Alloc::UNLIMITED;
            lines(
                super::cargo_test_cmds(alloc, Some(&mut memo), &root, &[path.to_string()]).unwrap(),
            )
        };
        let private = commands("td-secret/src/fido_uhid.rs");
        let shared = commands("td-secret/src/memory.rs");
        let has = |cmds: &[String], name| cmds.iter().any(|c| cmd_manifest_crate(c) == Some(name));
        for name in ["td-compositor", "td-ui", "td-web"] {
            assert!(!has(&private, name), "{name}");
            assert!(has(&shared, name), "{name}");
        }
        assert!(has(&private, "td-pass"));
    }

    /// td-aa has `src/shared.rs`, `src/other.rs`, `tests/x.rs`,
    /// `tests/y.rs` and `tests/fixtures/data.txt`; td-bb names only `tests/x.rs` and td-cc only
    /// `src/shared.rs`, each literally. Returns the crates `changed` selects.
    fn donor_tests_selection(changed: &[&str]) -> Vec<String> {
        let root = crate::test_temp::TempDir::new("td-reader-scope-tests").unwrap();
        for (name, source) in [
            ("td-aa", "pub fn value() {}\n"),
            ("td-bb", "include_str!(\"../../td-aa/tests/x.rs\");"),
            ("td-cc", "include_str!(\"../../td-aa/src/shared.rs\");"),
        ] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), source).unwrap();
        }
        std::fs::create_dir_all(root.join("td-aa/tests/fixtures")).unwrap();
        for file in [
            "src/shared.rs",
            "src/other.rs",
            "tests/x.rs",
            "tests/y.rs",
            "tests/fixtures/data.txt",
        ] {
            std::fs::write(root.join("td-aa").join(file), "fn value() {}\n").unwrap();
        }
        let paths: Vec<String> = changed.iter().map(|p| p.to_string()).collect();
        let cmds = cargo_test_cmds(&root, &paths).unwrap();
        let mut names: Vec<String> = cmds
            .iter()
            .filter_map(|c| cmd_manifest_crate(c).map(str::to_string))
            .collect();
        names.sort();
        names.dedup();
        names
    }

    #[test]
    fn a_donor_tests_file_selects_the_reader_that_names_it() {
        assert_eq!(
            donor_tests_selection(&["td-aa/tests/x.rs"]),
            ["td-aa", "td-bb"]
        );
    }

    #[test]
    fn an_unnamed_donor_tests_file_selects_no_reader() {
        assert_eq!(donor_tests_selection(&["td-aa/tests/y.rs"]), ["td-aa"]);
    }

    #[test]
    fn a_mixed_src_and_tests_diff_keeps_the_precise_first_hop() {
        assert_eq!(
            donor_tests_selection(&["td-aa/src/other.rs", "td-aa/tests/y.rs"]),
            ["td-aa"]
        );
        assert_eq!(
            donor_tests_selection(&["td-aa/src/shared.rs", "td-aa/tests/y.rs"]),
            ["td-aa", "td-cc"]
        );
    }

    #[test]
    fn a_missing_or_non_rust_donor_tests_path_keeps_the_whole_edge() {
        // data.txt exists and no reader names it: only its extension
        // keeps the edge whole.
        for path in ["td-aa/tests/gone.rs", "td-aa/tests/fixtures/data.txt"] {
            assert_eq!(
                donor_tests_selection(&[path]),
                ["td-aa", "td-bb", "td-cc"],
                "{path}"
            );
        }
    }

    #[test]
    fn no_std_checks_follow_declared_libraries_and_their_dependencies() {
        let root = crate::test_temp::TempDir::new("td-no-std-reader").unwrap();
        for (name, deps, source) in [
            ("td-leaf", "", "#![no_std]\n"),
            (
                "td-parent",
                "[dependencies]\ntd-leaf = { path = \"../td-leaf\" }\n",
                "#![cfg_attr(not(test), no_std)]\n",
            ),
            ("td-other", "", "#![no_std]\n"),
            ("td-host", "", "pub fn now() {}\n"),
        ] {
            let base = root.join(name);
            std::fs::create_dir_all(base.join("src")).unwrap();
            std::fs::write(base.join("src/lib.rs"), source).unwrap();
            std::fs::write(
                base.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\n{deps}"),
            )
            .unwrap();
        }
        let checked = |commands: Vec<String>| -> Vec<String> {
            commands
                .iter()
                .filter(|c| c.contains(" no-std --manifest-path "))
                .map(|c| cmd_manifest_crate(c).unwrap().to_string())
                .collect()
        };
        let all = ["td-leaf", "td-other", "td-parent"];
        assert_eq!(checked(cargo_test_cmds_all(&root).unwrap()), all);
        let selected = cargo_test_cmds(&root, &["td-leaf/src/lib.rs".into()]).unwrap();
        assert_eq!(checked(selected), ["td-leaf", "td-parent"]);
    }

    /// Every roster crate must narrow to commands of both KINDS for itself.
    /// Without this the filter could yield a list without one, and a
    /// preflight over it would exit 0 having tested that crate not at all;
    /// and `render_cargo_test` prints the words "cargo test + clippy"
    /// unconditionally, so a crate that had lost its test line would advertise
    /// a run it no longer does.
    #[test]
    fn every_roster_crate_narrows_to_its_own_commands() {
        let root = repo_root();
        // An error, not an empty roster, is what the builder-only package
        // sandbox produces: `discover_gate_crates` refuses an empty one.
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let mut memo = ReaderGraphMemo::default();
        for krate in roster {
            let mine = super::cargo_test_cmds(
                &allocation::Alloc::UNLIMITED,
                Some(&mut memo),
                &root,
                &[format!("{}/src/lib.rs", krate.name)],
            )
            .expect("narrowing");
            for want in ["cargo test ", "cargo clippy "] {
                assert!(
                    mine.iter().any(|c| cargo_driver(&c.line, want)
                        && c.member_name() == Some(krate.name.as_str())),
                    "{} has no `{want}` command: {mine:?}",
                    krate.name
                );
            }
        }
    }

    #[test]
    fn metadata_does_not_depend_on_manifest_flag_spelling() {
        let alloc = allocation::Alloc::UNLIMITED;
        let line = "cargo test --manifest-path=td-db-server/Cargo.toml";
        assert_eq!(cmd_manifest_crate(line), None);
        let leg = CargoLeg::member(
            &alloc,
            "td-db-server",
            CargoAction::Test { suffix: None },
            line.into(),
        )
        .unwrap();
        assert!(leg.db_test());
        assert_eq!(leg.group_key(), Some("td-db-server"));
        assert!(!engine_keyed_line(&leg));
        assert!(render_cargo_test(std::slice::from_ref(&leg)).contains("td-db-server/Cargo.toml"));
        let crypto = CargoLeg::member(
            &alloc,
            "td-crypto",
            CargoAction::Clippy,
            "cargo clippy --manifest-path=td-crypto/Cargo.toml".into(),
        )
        .unwrap();
        assert!(crypto.crypto());
        assert!(CargoLeg::member(
            &allocation::Alloc::new(0),
            "td-db-server",
            CargoAction::Test { suffix: None },
            line.into()
        )
        .is_err());
    }

    #[test]
    fn engine_key_requires_the_planned_manifest_and_action() {
        let alloc = allocation::Alloc::UNLIMITED;
        for (text, expected) in [
            (
                "cargo test --frozen --manifest-path td-demo/Cargo.toml",
                true,
            ),
            (
                "cargo test --frozen --manifest-path td-demo/Cargo.toml --bins",
                true,
            ),
            ("cargo test --frozen --manifest-path td-demo", false),
            (
                "cargo test --frozen --manifest-path td-other/Cargo.toml",
                false,
            ),
            (
                "cargo test --frozen --manifest-path td-demo/Cargo.toml.other",
                false,
            ),
            (
                "cargo clippy --frozen --manifest-path td-demo/Cargo.toml",
                false,
            ),
        ] {
            let leg = CargoLeg::member(
                &alloc,
                "td-demo",
                CargoAction::Test { suffix: None },
                text.into(),
            )
            .unwrap();
            assert_eq!(engine_keyed_line(&leg), expected, "{text}");
        }
    }

    #[test]
    fn cargo_legs_propagate_storage_refusals() {
        let tmp = crate::test_temp::TempDir::new("refused-plan").unwrap();
        let root = tmp.to_path_buf();
        let member = root.join("td-demo");
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            concat!(
                "[package]\nname = \"td-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
                "[package.metadata.td-gate]\nclippy-all-targets = true\n",
                "test-args = \"--include-ignored\"\ngate-test-args = \"--bins\"\n",
                "native-compositor-tests = true\n[workspace]\n",
            ),
        )
        .unwrap();
        std::fs::write(member.join("src/lib.rs"), "#![no_std]\n").unwrap();
        let unlimited = allocation::Alloc::UNLIMITED;
        let expected = super::cargo_test_cmds_all(&unlimited, &root).unwrap();
        let report = super::preflight_cmd(&unlimited, None, &root, "cargo-test", &[]).unwrap();
        assert!(report.contains("rustfmt --check"));
        let mut rendered = false;
        for allowance in 0..256 {
            let result = super::preflight_cmd(
                &allocation::Alloc::new(allowance),
                None,
                &root,
                "cargo-test",
                &[],
            )
            .unwrap();
            if result == report {
                rendered = true;
                break;
            }
            assert!(matches!(
                result,
                std::borrow::Cow::Borrowed("  cargo-test: UNAVAILABLE — buffer allocation refused")
            ));
        }
        assert!(rendered);
        assert!(expected.iter().any(|leg| leg.action == CargoAction::Native));
        assert!(expected.iter().any(|leg| leg.action == CargoAction::NoStd));
        let mut success = false;
        for allowance in 0..256 {
            match super::cargo_test_cmds_all(&allocation::Alloc::new(allowance), &root) {
                Ok(plan) => {
                    assert_eq!(plan, expected);
                    success = true;
                    break;
                }
                Err(msg) => assert!(msg.is_empty(), "{allowance}: {msg}"),
            }
        }
        assert!(success);
        assert_eq!(
            super::cargo_test_cmds_all(&unlimited, &root).unwrap(),
            expected
        );
        let legs = fixture_legs(&["true".into()]);
        for allowance in 0..=2 {
            assert_eq!(
                run_cargo_groups_on(
                    &allocation::Alloc::new(allowance),
                    &tmp,
                    &legs,
                    false.into(),
                    None,
                    None,
                    None
                ),
                1
            );
        }
        assert_eq!(
            run_cargo_groups_on(&unlimited, &tmp, &legs, false.into(), None, None, None),
            0
        );
        let jobs = crate::host_bin::BuildJobs {
            count: "1",
            makeflags: None,
            libraries: None,
            hidden: None,
        };
        let native =
            CargoLeg::member(&unlimited, "td-demo", CargoAction::Native, "true".into()).unwrap();
        let (code, _) = run_cargo_captured(
            &allocation::Alloc::new(0),
            &tmp,
            &native,
            jobs,
            &SharedTools::default(),
            &mut crate::native_tests::NativeTimes::default(),
            false,
        );
        assert_eq!(code, 1);
    }

    #[test]
    fn every_planned_leg_matches_its_rendered_command() {
        let legs = super::cargo_test_cmds_all(&allocation::Alloc::UNLIMITED, &repo_root()).unwrap();
        let roster = discover_gate_crates(&repo_root()).unwrap();
        for member in roster {
            let mut tests = legs
                .iter()
                .filter(|leg| leg.member_name() == Some(member.name.as_str()) && leg.is_test());
            let primary = tests.next_back().unwrap();
            assert_eq!(
                primary.test_suffix(),
                member.test_args.as_deref(),
                "{}",
                member.name
            );
            if let Some(extra) = tests.next() {
                assert_eq!(
                    extra.test_suffix(),
                    member.gate_test_args.as_deref(),
                    "{}",
                    member.name
                );
                assert!(tests.next().is_none());
            }
        }
        for leg in legs {
            let cmd = leg.line.as_str();
            assert_eq!(leg.member_name(), cmd_manifest_crate(cmd), "{cmd}");
            assert_eq!(
                leg.action == CargoAction::Format,
                is_format_check(cmd),
                "{cmd}"
            );
            assert_eq!(
                leg.action == CargoAction::Native,
                native_command(cmd),
                "{cmd}"
            );
            assert_eq!(
                leg.crypto(),
                cmd.contains(" gate-crates crypto-cargo "),
                "{cmd}"
            );
            assert_eq!(leg.is_test(), cargo_driver(cmd, "cargo test "), "{cmd}");
            assert_eq!(
                leg.action == CargoAction::Clippy,
                cargo_driver(cmd, "cargo clippy "),
                "{cmd}"
            );
            assert_eq!(
                leg.action == CargoAction::NoStd,
                cmd.contains("' no-std --manifest-path "),
                "{cmd}"
            );
            if is_workspace_cmd(cmd) {
                assert_eq!(cmd_manifest_crate(cmd), None, "{cmd:?}");
                continue;
            }
            let krate = cmd_manifest_crate(cmd).unwrap_or_else(|| panic!("{cmd:?}: unparsed"));
            assert!(
                cmd.contains(&format!("--manifest-path {krate}/Cargo.toml")),
                "{cmd:?} is not `--manifest-path <crate>/Cargo.toml`"
            );
        }
    }

    /// The allocation debt inventory is read by the guard alone, which the
    /// cargo-test preflight runs before any cargo command: on its own it
    /// selects that preflight, no target and no crate legs, and beside a
    /// crate's change it changes nothing: not its legs and not its recipe-checks scope.
    #[test]
    fn the_debt_inventory_selects_the_guard_and_no_crate_legs() {
        for path in [
            crate::allocation_guard::INVENTORY,
            "builder/allocation-debt/td-mta.tsv",
        ] {
            selects_the_guard_and_no_crate_legs(path);
        }
    }

    fn selects_the_guard_and_no_crate_legs(inventory: &str) {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let inventory = inventory.to_string();
        // Outside every staged local-source tree, so no recipe key holds it.
        let roster = std::fs::read_to_string(root.join("seed/local-source-roster.txt")).unwrap();
        for line in roster.lines().filter(|l| !l.starts_with('#')) {
            let mut fields = line.split_whitespace().skip(1);
            let main = fields.next().into_iter();
            let trees = fields.next().into_iter().flat_map(|t| t.split(','));
            for tree in main.chain(trees) {
                assert!(!inventory.starts_with(&format!("{tree}/")), "{tree}");
            }
        }
        // Nor in the engine fingerprint, which every memo key holds.
        assert!(!inventory.starts_with("builder/src/"));
        let selection = compute_selection(&root, std::slice::from_ref(&inventory));
        assert_eq!(selection.preflights, ["cargo-test"]);
        assert!(selection.targets.is_empty(), "{:?}", selection.targets);
        let alone = cargo_test_cmds(&root, std::slice::from_ref(&inventory)).unwrap();
        assert!(alone.iter().any(|c| is_workspace_cmd(c)), "{alone:?}");
        assert!(
            alone.iter().all(|c| cmd_manifest_crate(c).is_none()),
            "{alone:?}"
        );
        for krate in ["td-mta/src/lib.rs", "td-layout/src/lib.rs"] {
            let without = cargo_test_cmds(&root, &[krate.to_string()]).unwrap();
            let with = cargo_test_cmds(&root, &[krate.to_string(), inventory.clone()]).unwrap();
            assert_eq!(with, without, "{krate}");
        }
        // Nor does it widen the recipe-checks scope of a change that has one.
        let layout = "td-layout/src/lib.rs".to_string();
        let targets = compute_selection(&root, std::slice::from_ref(&layout)).targets;
        assert!(runs_recipe_checks(&targets), "{targets:?}");
        let alone = check_scope(&root, std::slice::from_ref(&layout), &targets);
        assert!(alone.is_some());
        assert_eq!(
            check_scope(&root, &[layout.clone(), inventory.clone()], &targets),
            alone
        );
        assert_eq!(
            compute_selection(&root, &[layout.clone(), inventory.clone()]).targets,
            targets
        );
    }

    /// The narrowing itself, in both directions. The unsound direction is the
    /// one that matters: anything the rule does not recognise must take the
    /// whole table, so a new path shape or an unmapped file fails safe.
    #[test]
    fn cargo_commands_narrow_to_the_crate_its_readers_and_the_workspace() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let all = gate_cmds().len();
        let one = |p: &str| cargo_test_cmds(&root, &[p.to_string()]).expect("narrowing");
        let names = |cmds: &[String]| -> Vec<String> {
            let mut out: Vec<String> = cmds
                .iter()
                .filter_map(|c| cmd_manifest_crate(c).map(str::to_string))
                .collect();
            out.sort_unstable();
            out.dedup();
            out
        };
        let workspace = |cmds: &[String]| cmds.iter().filter(|c| is_workspace_cmd(c)).count();
        // td-review: the workspace suite and its own, nothing else — nobody
        // reads it.
        let review = one("td-review/src/land.rs");
        assert_eq!(review.len(), 6, "{review:?}");
        assert_eq!(workspace(&review), 3);
        assert_eq!(names(&review), ["td-review"]);
        let vm = one("td-vm/src/bin/td-vm-registrar.rs");
        assert_eq!(workspace(&vm), 3);
        // An embedded crate nobody else reads: the same shape.
        let sh = one("td-sh/src/main.rs");
        assert_eq!(sh.len(), 5, "{sh:?}");
        assert_eq!(names(&sh), ["td-sh"]);
        assert_eq!(
            names(&one("td-sh-syntax/src/pattern.rs")),
            ["td-mux", "td-mux-core", "td-sh", "td-sh-syntax"]
        );
        // td-setup is now a target recipe with a realized-output check, but
        // no other host crate reads it: its host selection remains its own
        // commands and the workspace suite plus the native compositor case.
        let setup = one("td-setup/src/window.rs");
        assert_eq!(setup.len(), 6, "{setup:?}");
        assert_eq!(names(&setup), ["td-setup"]);
        assert_eq!(
            names(&one("td-setup-model/src/welcome.rs")),
            ["td-setup", "td-setup-model"]
        );
        // td-web reads td-page, which reads nothing of td-web's: its suite
        // and the workspace's, not td-page's or td-page's other reader.
        let web = one("td-web/src/app.rs");
        assert_eq!(workspace(&web), 3);
        assert_eq!(names(&web), ["td-web"]);
        // The widgets and compositor share the report-text predicate.
        let comp = one("td-vt/src/reportable.rs");
        assert_eq!(
            names(&comp),
            [
                "td-agent",
                "td-compositor",
                "td-desktop",
                "td-desktop-peer",
                "td-dmabuf-copy",
                "td-dua",
                "td-editor",
                "td-editor-model",
                "td-firstboot",
                "td-gpu-linux",
                "td-jail",
                "td-login",
                "td-mail",
                "td-mixer",
                "td-mux",
                "td-mux-core",
                "td-news",
                "td-pass",
                "td-pdf-view",
                "td-photo",
                "td-pinentry",
                "td-portal",
                "td-review",
                "td-seatd",
                "td-secret",
                "td-settings",
                "td-setup",
                "td-setup-model",
                "td-software",
                "td-taskmgr",
                "td-term",
                "td-ui",
                "td-video",
                "td-vmm-viewer",
                "td-vt",
                "td-web",
                "td-widgets"
            ]
        );
        // td-agent's, td-photo's, td-mail's, td-pass's, td-pinentry's and
        // td-web's native cases make their commands three, as do those for
        // td-setup, td-video and td-vmm-viewer.
        // td-dua, td-mux, td-mux-core, td-news, td-review, td-settings, td-software and td-term, toolkit
        // consumers with no native case, add two each.
        // td-crypto's test-only P-256 oracle is td-fido's, which reads no
        // compositor source, so td-crypto is not a reader here.
        // td-authd, td-install, td-open, td-ssh, td-ssh-interop, td-update,
        // td-vm and td-vm-guest embed named files of readers, none of which
        // reaches this one, so they are not here. td-sandbox, td-init and
        // td-sh take their PTY from td-pty, not the toolkit, so neither they
        // nor td-boot and td-kexec, which read td-init's console identity,
        // are readers here.
        // td-review also tests --bins.
        // The format check rides with the workspace.
        // td-mixer reads the toolkit for its panel, td-desktop for its viewer and
        // td-pdf-view for its window, with its native window case.
        // td-vt and td-widgets each contribute test and clippy.
        // td-gpu-linux tests the client encoder against td-widgets, adding test and clippy.
        // td-dmabuf-copy uses td-gpu-linux for snapshots, adding two more.
        let declared = names(&comp)
            .iter()
            .filter(|name| no_std::declares(&allocation::Alloc::UNLIMITED, &root, name).unwrap())
            .count();
        let binary_suites = ["td-review"];
        for name in binary_suites {
            assert!(crate_tests(&comp, name).any(|cmd| cmd.ends_with(" --bins")));
        }
        assert_eq!(comp.len(), 90 + binary_suites.len() + declared, "{comp:?}");
        // The `td-vm/` others spell is a path in a home directory or a ref.
        assert_eq!(names(&vm), ["td-vm", "td-vm-guest"]);
        // td-infra mounts td-busd's bus client, codec and portal request.
        assert_eq!(
            names(&one("td-busd/Cargo.toml")),
            [
                "td-agent",
                "td-audio",
                "td-authd",
                "td-busd",
                "td-compositor",
                "td-desktop",
                "td-desktop-peer",
                "td-dua",
                "td-editor",
                "td-firstboot",
                "td-infra",
                "td-install",
                "td-jail",
                "td-login",
                "td-mail",
                "td-mixer",
                "td-news",
                "td-open",
                "td-pass",
                "td-pdf-view",
                "td-photo",
                "td-pinentry",
                "td-portal",
                "td-review",
                "td-seatd",
                "td-secret",
                "td-settings",
                "td-setup",
                "td-software",
                "td-ssh",
                "td-ssh-interop",
                "td-taskmgr",
                "td-term",
                "td-ui",
                "td-update",
                "td-video",
                "td-vm",
                "td-vm-guest",
                "td-vmm-viewer",
                "td-web"
            ]
        );
        // td-authd reads the private consent codec independently of the
        // installer. Changes to the boot protocol reach the installer
        // and its wizard without bringing in the supervisor's readers.
        assert_eq!(
            names(&one("td-boot/src/protocol.rs")),
            [
                "td-boot",
                "td-infra",
                "td-install",
                "td-kexec",
                "td-setup",
                "td-update"
            ]
        );
        // The order holds within a narrowed list: the format check, then every
        // test before any clippy, the workspace first.
        assert!(comp
            .first()
            .is_some_and(|c| c.ends_with(" gate-crates fmt --all")));
        assert!(comp
            .get(1)
            .is_some_and(|c| c.starts_with("cargo test --frozen --workspace")));
        let last_test = comp
            .iter()
            .rposition(|c| c.starts_with("cargo test "))
            .unwrap_or(0);
        let first_clippy = comp
            .iter()
            .position(|c| c.starts_with("cargo clippy "))
            .unwrap_or(comp.len());
        assert!(last_test < first_clippy, "{comp:?}");
        // The engine, an unmapped path, or an empty diff take the whole table.
        assert_eq!(one("builder/src/affected.rs").len(), all);
        assert_eq!(one("recipes/src/catalog.rs").len(), all);
        assert_eq!(one("engine/src/lib.rs").len(), all);
        assert_eq!(one("who/knows.rs").len(), all);
        assert_eq!(cargo_test_cmds(&root, &[]).expect("narrowing").len(), all);
        // A prefix is not a directory: `td-reviewer/` is a different crate.
        assert_eq!(one("td-reviewer/src/main.rs").len(), all);
        // Nor may a `..` that starts with the crate and names another.
        assert_eq!(one("td-review/../td-sh/src/main.rs").len(), all);
        // Two crates take the union of what each brings.
        let two = cargo_test_cmds(
            &root,
            &[
                "td-review/src/land.rs".to_string(),
                "td-sh/src/main.rs".to_string(),
            ],
        )
        .expect("narrowing");
        assert_eq!(two.len(), 8, "{two:?}");
        assert_eq!(names(&two), ["td-review", "td-sh"]);
        // One narrowable path does not license the OTHERS in the same diff.
        assert_eq!(
            cargo_test_cmds(
                &root,
                &[
                    "td-review/src/land.rs".to_string(),
                    "recipes/src/catalog.rs".to_string()
                ]
            )
            .expect("narrowing")
            .len(),
            all,
            "a mixed diff must take the whole table"
        );
        // A builder file no crate leg observes takes the workspace alone, and
        // beside a crate adds nothing to it; a crate-leg source takes all.
        let workspace =
            cargo_test_cmds(&root, &["builder/src/main.rs".to_string()]).expect("narrowing");
        assert!(names(&workspace).is_empty(), "{workspace:?}");
        assert!(
            workspace.iter().any(|c| c.contains("--workspace")),
            "{workspace:?}"
        );
        assert!(
            workspace.iter().any(|c| is_format_check(c)),
            "{workspace:?}"
        );
        assert_eq!(
            cargo_test_cmds(
                &root,
                &[
                    "td-review/src/land.rs".to_string(),
                    "builder/src/gates.rs".to_string()
                ]
            )
            .expect("narrowing"),
            one("td-review/src/land.rs")
        );
        for source in CRATE_LEG_SOURCES {
            assert!(root.join(source).is_file(), "{source} is not in the tree");
            assert_eq!(one(source).len(), all, "{source}");
        }
        assert_eq!(one("Cargo.lock").len(), all);
    }

    #[test]
    fn recipe_definitions_keep_workspace_commands_and_scoped_recipe_builds() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let definitions = vec![
            "recipes/src/recipes/linux-x86-64.config".to_string(),
            "recipes/src/recipes/td-boot.rs".to_string(),
            "recipes/src/recipes/td-install.rs".to_string(),
        ];
        let workspace = cargo_test_cmds(&root, &["builder/src/main.rs".to_string()]).unwrap();
        assert_eq!(cargo_test_cmds(&root, &definitions).unwrap(), workspace);
        assert_eq!(workspace.len(), 3);
        assert!(workspace.iter().any(|c| is_format_check(c)));
        assert!(workspace
            .iter()
            .any(|c| c == "cargo test --frozen --workspace"));
        assert!(workspace
            .iter()
            .any(|c| c == "cargo clippy --frozen --workspace -- -D unused"));
        let selection = compute_selection(&root, &definitions);
        assert!(selection.preflights.iter().any(|p| p == "cargo-test"));
        assert!(selection.targets.iter().any(|t| t == "recipe-checks"));
        assert!(selection
            .preflights
            .iter()
            .any(|p| p == "local-source-roster"));
        assert_eq!(
            check_scope(&root, &definitions, &selection.targets),
            Some(definitions)
        );
    }

    #[test]
    fn recipe_definitions_keep_mixed_crate_readers_and_workspace_coverage() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        for krate in ["td-mta", "td-review", "td-json"] {
            let source = format!("{krate}/src/lib.rs");
            let mixed = cargo_test_cmds(
                &root,
                &["recipes/src/recipes/td-boot.rs".to_string(), source.clone()],
            )
            .unwrap();
            assert_eq!(
                mixed,
                cargo_test_cmds(&root, &["builder/src/main.rs".to_string(), source]).unwrap(),
                "{krate}"
            );
            assert!(mixed.iter().any(|c| c == "cargo test --frozen --workspace"));
        }
    }

    #[test]
    fn google_syntax_checks_both_protocol_endpoints() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            return;
        }
        let path = "net/src/infra/syntax.rs";
        let cmds = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
        assert_eq!(
            cmds,
            cargo_test_cmds(&root, &["td-infra/src/google.rs".to_string()]).unwrap()
        );
    }

    #[test]
    fn agent_fixture_paths_do_not_pull_in_unrelated_tests() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            return;
        }
        let all = cargo_test_cmds_all(&root).unwrap();
        let expected: Vec<_> = all
            .iter()
            .filter(|cmd| matches!(cmd_manifest_crate(cmd), None | Some("td-agent")))
            .cloned()
            .collect();
        let screen = "td-agent/src/screen.rs".to_string();
        let selected = cargo_test_cmds(&root, std::slice::from_ref(&screen)).unwrap();
        assert_eq!(selected.len(), expected.len());
        assert_eq!(selected, expected);
        for other in [
            "td-agent/src/jail.rs",
            "td-agent/Cargo.toml",
            "td-agent/src/deleted.rs",
        ] {
            let mixed = cargo_test_cmds(&root, &[screen.clone(), other.into()]).unwrap();
            assert!(crate_tests(&mixed, "td-jail").next().is_some(), "{other}");
        }
        let mixed = cargo_test_cmds(&root, &[screen, "td-compositor/src/bar.rs".into()]).unwrap();
        let both: Vec<_> = all
            .into_iter()
            .filter(|cmd| {
                expected.contains(cmd)
                    || cmd_manifest_crate(cmd) == Some("td-compositor")
                    || native_command(cmd)
            })
            .collect();
        assert_eq!(mixed.len(), both.len());
        assert_eq!(mixed, both);
    }

    #[test]
    fn private_compositor_edits_run_the_tool_and_all_native_consumers() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            return;
        };
        let all = cargo_test_cmds_all(&root).unwrap();
        let expected: Vec<_> = all
            .iter()
            .filter(|cmd| {
                matches!(cmd_manifest_crate(cmd), None | Some("td-compositor"))
                    || cmd.contains(" gate-crates native-compositor ")
            })
            .cloned()
            .collect();
        let native = roster.iter().filter(|k| k.native_compositor_tests).count();
        assert!(native > 0);
        assert_eq!(
            expected
                .iter()
                .filter(|cmd| cmd.contains(" gate-crates native-compositor "))
                .count(),
            native
        );
        let paths = ["td-compositor/src/bar.rs".to_string()];
        let plan =
            super::cargo_test_cmds(&allocation::Alloc::UNLIMITED, None, &root, &paths).unwrap();
        let selected = plan.iter().map(|c| c.line.clone()).collect::<Vec<_>>();
        eprintln!("private compositor change selects {} commands including {native} native consumers, expected {}", selected.len(), expected.len());
        assert_eq!(selected.len(), expected.len());
        assert_eq!(selected, expected);
        assert_eq!(
            render_cargo_test(&plan)
                .matches("[native compositor tool + tests only]")
                .count(),
            native
        );
        let targets = compute_selection(&root, &paths).targets;
        assert!(targets.iter().any(|t| t == "recipe-checks"));
        assert_eq!(check_scope(&root, &paths, &targets).unwrap(), paths);
        let private: Vec<String> = PRIVATE_COMPOSITOR_SOURCES
            .iter()
            .map(|p| p.to_string())
            .collect();
        let cleared = cleared_preflights(
            &allocation::Alloc::UNLIMITED,
            None,
            &root,
            &private,
            &str::to_string,
        )
        .unwrap();
        for cmd in &all {
            assert_eq!(cleared.contains(cmd), !expected.contains(cmd), "{cmd}");
        }
        for other in [
            "td-compositor/src/keyboard.rs",
            "td-compositor/Cargo.toml",
            "td-agent/src/main.rs",
        ] {
            let mixed = cargo_test_cmds(&root, &[paths[0].clone(), other.into()]).unwrap();
            assert!(crate_tests(&mixed, "td-agent").next().is_some(), "{other}");
            assert!(mixed.len() > expected.len(), "{other}");
        }
    }

    #[test]
    fn private_compositor_rejects_assembled_and_runtime_paths() {
        let changed = ["td-compositor/src/bar.rs".to_string()];
        let missed: Vec<_> = [
            ("td-ui", r#"std::fs::read(format!("../td-compositor/src/{file}"));"#),
            ("td-client", r#"std::fs::read_dir(Path::new("../td-compositor/src/filter.rs").parent().unwrap());"#),
            ("td-client", r#"["../td-composito", "r/src/bar.rs"].concat()"#),
        ].into_iter().filter(|(reader, source)| !may_read_compositor(reader, source, &changed)).collect();
        assert!(missed.is_empty(), "{missed:?}");
    }

    #[test]
    fn private_compositor_requires_a_complete_import_scan() {
        let temp = crate::test_temp::TempDir::new("td-compositor-scope").unwrap();
        let root = temp.join("fixture");
        for name in ["td-compositor", "td-client"] {
            let dir = root.join(name);
            std::fs::create_dir_all(dir.join("src")).unwrap();
            std::fs::write(dir.join("src/lib.rs"), "").unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
        }
        let paths = ["td-compositor/src/bar.rs".to_string()];
        let bar = root.join(&paths[0]);
        let lib = root.join("td-client/src/lib.rs");
        let all = cargo_test_cmds_all(&root).unwrap();
        let select = || cargo_test_cmds(&root, &paths).unwrap();
        assert_eq!(select(), all);
        std::os::unix::fs::symlink(&lib, &bar).unwrap();
        assert_eq!(select(), all);
        std::fs::remove_file(&bar).unwrap();
        std::fs::write(&bar, "").unwrap();
        std::fs::write(
            &lib,
            r#"const SOCKET: &str = "/run/td-compositor/1000/desktop";"#,
        )
        .unwrap();
        assert!(select().len() < all.len());
        for read in [
            r#"include_str!("../../td-compositor/src/bar.rs");"#,
            r#"std::fs::read_dir("../td-compositor");"#,
            r#"Path::new("td-compositor").join("src").join(name);"#,
            r#"concat!("../td-compo", "sitor/src/", "bar.rs");"#,
            r#"include!(concat!("checks", ".inc"));"#,
            r#"#[path = "../../td-compositor/src/vm_wire.rs"] mod vm_wire;"#,
        ] {
            std::fs::write(&lib, read).unwrap();
            assert_eq!(select(), all, "{read}");
        }
        let shared = root.join("td-compositor/src/vm_wire.rs");
        std::fs::write(&shared, "").unwrap();
        assert!(select().len() < all.len());
        std::fs::write(&shared, r#"include_str!("bar.rs");"#).unwrap();
        assert_eq!(select(), all);
        std::fs::write(&lib, "").unwrap();
        std::fs::write(root.join("td-client/Cargo.toml"),
            "[package]\nname = \"td-client\"\nversion = \"0.1.0\"\n[dependencies]\ntd-compositor = { path = \"../td-compositor\" }\n").unwrap();
        assert_eq!(select(), all);
    }

    #[test]
    fn control_engine_source_keeps_the_evaluators_readers() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            return;
        }
        let changed = [
            "BUILD-CACHE.md",
            "builder/src/main.rs",
            "builder/src/run_record.rs",
            "builder/src/scan.rs",
            "builder/src/seed_gc.rs",
            "builder/src/worktree_gc.rs",
            "engine/src/local_source.rs",
            "recipes/src/bin/td-recipe-eval.rs",
            "recipes/src/bin/td_recipe_eval/check_runner.rs",
        ]
        .map(String::from);
        let selected = cargo_test_cmds(&root, &changed).unwrap();
        let expected = cargo_test_cmds(&root, &["td-infra/src/preflight.rs".into()]).unwrap();
        eprintln!(
            "selected {} of {} commands",
            selected.len(),
            cargo_test_cmds_all(&root).unwrap().len()
        );
        assert_eq!(selected.len(), expected.len());
        assert_eq!(selected, expected);
    }

    #[test]
    fn control_engine_sources_narrow_only_cargo() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            return;
        }
        let workspace = cargo_test_cmds(&root, &["builder/src/main.rs".into()]).unwrap();
        assert!(workspace
            .iter()
            .any(|c| c == "cargo test --frozen --workspace"));
        assert!(workspace.iter().all(|c| cmd_manifest_crate(c).is_none()));
        for &path in CONTROL_ENGINE_SOURCES {
            assert!(target_included_consumers(path).is_none(), "{path}");
            let changed = [path.to_string()];
            let selection = compute_selection(&root, &changed);
            assert!(
                selection.preflights.iter().any(|p| p == "net-test"),
                "{path}"
            );
            for gate in ["check-engine", "recipe-rs", "recipe-checks"] {
                assert!(
                    selection.targets.iter().any(|t| t == gate),
                    "{path}: {gate}"
                );
            }
            assert!(check_scope(&root, &changed, &selection.targets).is_none());
        }
        let sources: Vec<_> = CONTROL_ENGINE_SOURCES
            .iter()
            .map(|p| p.to_string())
            .collect();
        assert_eq!(cargo_test_cmds(&root, &sources).unwrap(), workspace);
        let mixed = [
            "td-review/src/lib.rs".into(),
            "engine/src/local_source.rs".into(),
        ];
        assert!(check_scope(&root, &mixed, &["recipe-checks".into()]).is_none());
        assert_eq!(
            cargo_test_cmds(&root, &mixed).unwrap(),
            cargo_test_cmds(&root, &["td-review/src/lib.rs".into()]).unwrap()
        );

        let cleared = cleared_preflights(
            &allocation::Alloc::UNLIMITED,
            None,
            &root,
            &["engine/src/local_source.rs".into()],
            &str::to_string,
        )
        .unwrap();
        for cmd in cargo_test_cmds_all(&root).unwrap() {
            assert_eq!(cleared.contains(&cmd), !workspace.contains(&cmd), "{cmd}");
        }
    }

    #[test]
    fn control_engine_sources_stay_out_of_indirect_imports() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            return;
        }
        // A module mounted by a crate must not pull in a control module.
        let mut files = Vec::new();
        collect_rs_files(&root.join("engine/src"), &mut files);
        for file in files {
            let path = file.strip_prefix(&root).unwrap().to_str().unwrap();
            if path == "engine/src/lib.rs" || CONTROL_ENGINE_SOURCES.contains(&path) {
                continue;
            }
            let text = strip_line_comments(&std::fs::read_to_string(&file).unwrap());
            for source in CONTROL_ENGINE_SOURCES {
                let module = Path::new(source).file_stem().unwrap().to_str().unwrap();
                assert!(!text.contains(module), "{path} names {module}");
            }
        }
    }

    #[test]
    fn control_engine_uncertainty_restores_all_crates() {
        let temp = crate::test_temp::TempDir::new("td-engine-readers").unwrap();
        let root = temp.join("fixture");
        std::fs::create_dir_all(root.join("td-aa/src")).unwrap();
        std::fs::create_dir_all(root.join("engine/src")).unwrap();
        let manifest = root.join("td-aa/Cargo.toml");
        let package = "[package]\nname = \"td-aa\"\nversion = \"0.1.0\"\n";
        std::fs::write(&manifest, package).unwrap();
        let reader = root.join("td-aa/src/lib.rs");
        std::fs::write(&reader, "").unwrap();
        let path = "engine/src/local_source.rs";
        let source = root.join(path);
        let all = cargo_test_cmds_all(&root).unwrap();
        let select = || cargo_test_cmds(&root, &[path.into()]).unwrap();
        assert_eq!(select(), all);
        std::os::unix::fs::symlink(&reader, &source).unwrap();
        assert_eq!(select(), all);
        std::fs::remove_file(&source).unwrap();
        std::fs::write(&source, "").unwrap();
        assert!(select().len() < all.len());
        for read in [
            r#"include_str!("../../engine/src/local_source.rs");"#,
            r#"concat!("../../en", "gine/src/loc", "al_source.rs");"#,
            r#"Path::new("../../engine/src").join(name);"#,
            r#"format!("../../engine/src/{name}.rs");"#,
            r#"root.join("engine").join("src").join(name);"#,
            r#"std::fs::read_dir(concat!("../en", "gine/src"));"#,
            r#"const QUOTE: char = '"'; std::fs::read_dir(concat!("../en", "gine/src"));"#,
            r#"include_str!(concat!("../../en", "gine/src/", "lib.rs"));"#,
            r#"#[path = "../../engine/src/lib.rs"] mod engine;"#,
        ] {
            std::fs::write(&reader, read).unwrap();
            assert_eq!(select(), all, "{read}");
        }
        std::fs::write(&reader, r#"include!("checks.inc");"#).unwrap();
        std::fs::write(
            root.join("td-aa/src/checks.inc"),
            r#"include_str!("../../engine/src/local_source.rs");"#,
        )
        .unwrap();
        assert_eq!(select(), all);
        std::fs::write(&reader, r#"include!(concat!("checks", ".inc"));"#).unwrap();
        assert_eq!(select(), all);
        std::fs::write(&reader, "").unwrap();
        std::fs::write(manifest, format!("{package}[lib]\npath = \"../{path}\"\n")).unwrap();
        assert_eq!(select(), all);
    }

    #[test]
    fn control_engine_scan_follows_non_rust_files_in_other_crates() {
        let temp = crate::test_temp::TempDir::new("td-engine-imports").unwrap();
        let root = temp.join("fixture");
        for name in ["td-aa", "td-bb"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), "").unwrap();
        }
        std::fs::write(
            root.join("td-aa/src/lib.rs"),
            r#"include!("../../td-bb/src/checks.inc");"#,
        )
        .unwrap();
        let hidden = root.join("td-bb/src/checks.inc");
        std::fs::write(&hidden, "").unwrap();
        let roster = discover_gate_crates(&root).unwrap();
        assert!(!control_engine_reader(&root, &roster).unwrap());
        std::fs::write(
            &hidden,
            r#"include_str!("../../engine/src/local_source.rs");"#,
        )
        .unwrap();
        assert!(control_engine_reader(&root, &roster).unwrap());
    }

    #[test]
    fn evaluator_sources_run_workspace_legs_and_their_readers() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let all = cargo_test_cmds_all(&root).unwrap();
        let expected = cargo_test_cmds(&root, &["td-infra/src/preflight.rs".to_string()]).unwrap();
        assert!(expected.iter().any(|c| c.contains("--workspace")));
        assert!(expected
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-infra")));
        for path in [
            "recipes/src/bin/td-recipe-eval.rs",
            "recipes/src/bin/td_recipe_eval/check_runner.rs",
            "recipes/src/bin/td_recipe_eval/checks/native_boot.rs",
            "recipes/src/bin/td_recipe_eval/checks/native_boot/enrollment.rs",
        ] {
            let selected = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            // Keep the current evaluator reader set in sync with CHECKS.md.
            assert_eq!(selected, expected, "{path}");
            assert!(selected.len() < all.len(), "{path}");
        }
        for path in [
            "recipes/src/bin/other.rs",
            "recipes/src/bin/td_recipe_eval.rs",
            "recipes/src/bin/td-recipe-eval.rs.bak",
        ] {
            assert_eq!(
                cargo_test_cmds(&root, &[path.to_string()]).unwrap(),
                all,
                "{path}"
            );
        }
    }

    #[test]
    fn a_crate_naming_the_evaluator_tree_is_its_reader() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-evaluator-readers").unwrap();
        let root = _root_cleanup.join("fixture");
        for name in ["td-aa", "td-bb"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), "pub fn value() {}\n").unwrap();
        }
        let changed = vec!["recipes/src/bin/td_recipe_eval/check_runner.rs".to_string()];
        let crates = |cmds: Vec<String>| {
            let mut names: Vec<String> = cmds
                .iter()
                .filter_map(|c| cmd_manifest_crate(c).map(str::to_string))
                .collect();
            names.dedup();
            names
        };
        assert!(crates(cargo_test_cmds(&root, &changed).unwrap()).is_empty());
        for read in [
            "const P: &str = include_str!(\"../../recipes/src/bin/td_recipe_eval/x.rs\");\n",
            "const P: &str = concat!(\"../td_recipe_eval\", \"/x.rs\");\n",
            "const P: &str = concat!(\"../../recip\", \"es/src/bin/td-recipe-eval.rs\");\n",
            "const P: &str = concat!(\"../../recipes/src/\", \"bin/td-recipe-eval.rs\");\n",
            "const P: &str = include_str!(\"../../recipes/src/../src/bin/x.rs\");\n",
        ] {
            std::fs::write(root.join("td-aa/src/probe.rs"), read).unwrap();
            assert_eq!(
                crates(cargo_test_cmds(&root, &changed).unwrap()),
                ["td-aa"],
                "{read}"
            );
        }
        std::fs::write(
            root.join("td-aa/src/probe.rs"),
            "const NAME: &str = \"td-recipe-eval\";\n",
        )
        .unwrap();
        assert!(crates(cargo_test_cmds(&root, &changed).unwrap()).is_empty());
    }

    #[test]
    fn shared_or_unrecognized_recipe_paths_keep_the_full_cargo_list() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let all = cargo_test_cmds_all(&root).unwrap();
        for path in [
            "recipes/build.rs",
            "recipes/Cargo.toml",
            "recipes/Cargo.lock",
            "recipes/src/catalog.rs",
            "engine/src/embed_scan.rs",
            "engine/src/sha256.rs",
            "engine/src/target_profile.rs",
            "engine/src/local_source.rs.bak",
            "recipes/src/fixtures/test.rs",
            "recipes/locks/uutils/Cargo.lock",
            "recipes/src/recipes/nested/td-boot.rs",
            "recipes/src/recipes/td-boot.rs.bak",
            "recipes/src/recipes/.td-boot.rs",
            "recipes/src/recipes/0boot.rs",
            "recipes/src/recipes/Boot.rs",
            "recipes/src/recipes/boot_name.rs",
            "recipes/src/recipes/.rs",
            "recipes/src/recipes/self.rs",
            "recipes/src/recipes/td-boot/../td-install.rs",
            "recipes/src/recipes-extra/td-boot.rs",
            "builder/src/affected.rs",
            "engine/src/lib.rs",
            "unknown.rs",
        ] {
            assert_eq!(
                cargo_test_cmds(
                    &root,
                    &[
                        "recipes/src/recipes/td-boot.rs".to_string(),
                        path.to_string(),
                    ]
                )
                .unwrap(),
                all,
                "{path}"
            );
        }
    }

    #[test]
    fn a_crate_naming_the_config_lock_reads_recipe_definitions() {
        for text in [
            "include_str!(\"../../recipes/src/recipes/linux-x86-64.config\")",
            "const LOCK: &str = \"recipes/linux-x86-64.config\";",
        ] {
            assert!(may_read_recipe_definitions(text), "{text}");
        }
    }

    #[test]
    fn standalone_recipe_definition_reads_disable_recipe_cargo_narrowing() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-recipe-definition-readers").unwrap();
        let root = _root_cleanup.join("fixture");
        let _ = std::fs::remove_dir_all(&root);
        for name in ["td-aa", "td-bb"] {
            std::fs::create_dir_all(root.join(name).join("src")).unwrap();
            std::fs::write(
                root.join(name).join("Cargo.toml"),
                format!("[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            std::fs::write(root.join(name).join("src/lib.rs"), "pub fn value() {}\n").unwrap();
        }
        let changed = vec!["recipes/src/recipes/td-boot.rs".to_string()];
        let all = cargo_test_cmds_all(&root).unwrap();
        assert_eq!(cargo_test_cmds(&root, &changed).unwrap().len(), 3);
        for path in [
            "src/probe.rs",
            "tests/probe.rs",
            "examples/probe.rs",
            "benches/probe.rs",
            "build.rs",
            "tools/probe.rs",
        ] {
            let file = root.join("td-aa").join(path);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            if path.starts_with("tools/") {
                std::fs::write(
                    root.join("td-aa/Cargo.toml"),
                    "[package]\nname = \"td-aa\"\nversion = \"0.1.0\"\n\n\
                     [[bin]]\nname = \"probe\"\npath = \"src/../tools/probe.rs\"\n",
                )
                .unwrap();
            }
            std::fs::write(&file, "// recipes/src/recipes/td-boot.rs\n").unwrap();
            assert_eq!(cargo_test_cmds(&root, &changed).unwrap().len(), 3, "{path}");
            for read in [
                "const RECIPE: &str = include_str!(\n\
                 \"../../recipes/src/recipes/td-boot.rs\"\n);\n",
                "const RECIPE: &str = include_str!(concat!(\n\
                 \"../../recipes/src/\", \"recipes/td-boot.rs\"\n));\n",
                "fn recipe() { let path = std::path::Path::new(\"../../recipes\")\n\
                 .join(\"src\").join(\"recipes\").join(\"td-boot.rs\"); }\n",
                "const RECIPE: &str = include_str!(concat!(\n\
                 \"../../recipes/s\", \"rc/recipes/td-boot.rs\"\n));\n",
                "const RECIPE: &str = include_str!(concat!(\n\
                 \"../../reci\", \"pes/src/reci\", \"pes/td-boot.rs\"\n));\n",
                "const RECIPE: &str = include_str!(\n\
                 \"../../recipes/src/bin/../recipes/td-boot.rs\"\n);\n",
            ] {
                std::fs::write(&file, read).unwrap();
                assert_eq!(
                    cargo_test_cmds(&root, &changed).unwrap(),
                    all,
                    "{path}: {read}"
                );
            }
            std::fs::remove_file(&file).unwrap();
        }
        assert!(cargo_test_cmds(&root, &changed).is_err());
        std::fs::write(
            root.join("td-aa/Cargo.toml"),
            "[package]\nname = \"td-aa\"\nversion = \"0.1.0\"\n\n\
             # path = \"../recipes/src/recipes/td-boot.rs\"\n",
        )
        .unwrap();
        assert_eq!(cargo_test_cmds(&root, &changed).unwrap().len(), 3);
        for declaration in [
            "build = \"tools/probe.rs\"",
            "\n[[test]]\nname = \"probe\"\npath = 'tools/probe.rs'",
        ] {
            std::fs::write(
                root.join("td-aa/Cargo.toml"),
                format!("[package]\nname = \"td-aa\"\nversion = \"0.1.0\"\n{declaration}\n"),
            )
            .unwrap();
            let file = root.join("td-aa/tools/probe.rs");
            std::fs::write(
                &file,
                "const RECIPE: &str = include_str!(\"../../recipes/src/recipes/td-boot.rs\");\n",
            )
            .unwrap();
            assert_eq!(
                cargo_test_cmds(&root, &changed).unwrap(),
                all,
                "{declaration}"
            );
            std::fs::remove_file(&file).unwrap();
            assert!(cargo_test_cmds(&root, &changed).is_err(), "{declaration}");
        }
        std::fs::create_dir_all(root.join("recipes/src/recipes")).unwrap();
        std::fs::write(
            root.join("recipes/src/recipes/td-boot.rs"),
            "pub fn recipe() {}\n",
        )
        .unwrap();
        std::fs::write(
            root.join("td-aa/Cargo.toml"),
            "[package]\nname = \"td-aa\"\nversion = \"0.1.0\"\n\n\
             [[test]]\nname = \"probe\"\npath = \"../recipes/src/recipes/td-boot.rs\"\n",
        )
        .unwrap();
        assert_eq!(cargo_test_cmds(&root, &changed).unwrap(), all);
    }

    #[test]
    fn taskmgr_source_routes_to_its_roster_pin_and_target_checks() {
        let root = repo_root();
        for path in [
            "td-taskmgr/Cargo.toml",
            "td-taskmgr/Cargo.lock",
            "td-taskmgr/src/collector.rs",
            "td-taskmgr/tests/parsers.rs",
            "td-taskmgr-model/src/parsers.rs",
        ] {
            let output = path_output(&root, path);
            assert!(
                output.contains("--manifest-path td-taskmgr/Cargo.toml"),
                "{path}: {output}"
            );
            assert!(
                output.contains("--workspace (builder/recipes/engine)"),
                "{path}: {output}"
            );
            assert!(!output.contains("local-source-roster"), "{path}: {output}");
            assert!(output.contains("td-builder check"), "{path}: {output}");
            assert!(output.contains("recipe-checks"), "{path}: {output}");
        }
        let docs = path_output(&root, "td-taskmgr/DESIGN.md");
        assert!(docs.contains("Selected checks: none"), "{docs}");
        assert!(gate_locks().iter().any(|(lock, members)| {
            lock == "td-taskmgr/Cargo.lock"
                && matches!(members, LockMembers::Roster { own, .. } if own == "td-taskmgr")
        }));
        let mixed = [
            "td-taskmgr/src/collector.rs".to_string(),
            "builder/src/affected.rs".to_string(),
        ];
        assert_eq!(cargo_test_cmds(&root, &mixed).unwrap(), gate_cmds());
        assert!(compute_selection(&root, &mixed)
            .targets
            .contains(&"check".to_string()));
    }

    #[test]
    fn photo_source_routes_to_its_roster_pin_and_target_checks() {
        let root = repo_root();
        for path in [
            "td-photo/Cargo.toml",
            "td-photo/Cargo.lock",
            "td-photo/src/develop.rs",
            "td-photo/tests/nef.rs",
            "td-photo-core/src/develop.rs",
        ] {
            let output = path_output(&root, path);
            assert!(
                output.contains("--manifest-path td-photo/Cargo.toml"),
                "{path}: {output}"
            );
            assert!(
                output.contains("--workspace (builder/recipes/engine)"),
                "{path}: {output}"
            );
            assert!(!output.contains("local-source-roster"), "{path}: {output}");
            assert!(output.contains("td-builder check"), "{path}: {output}");
            assert!(output.contains("recipe-checks"), "{path}: {output}");
            assert!(!output.contains("discovered crate"), "{path}: {output}");
        }
        let docs = path_output(&root, "td-photo/DESIGN.md");
        assert!(docs.contains("Selected checks: none"), "{docs}");
        assert!(gate_locks().iter().any(|(lock, members)| {
            lock == "td-photo/Cargo.lock"
                && matches!(members, LockMembers::Roster { own, .. } if own == "td-photo")
        }));
        let mixed = [
            "td-photo/src/develop.rs".to_string(),
            "builder/src/affected.rs".to_string(),
        ];
        assert_eq!(cargo_test_cmds(&root, &mixed).unwrap(), gate_cmds());
        assert!(compute_selection(&root, &mixed)
            .targets
            .contains(&"check".to_string()));
    }

    #[test]
    fn editor_source_routes_to_its_roster_pin_and_target_checks() {
        let root = repo_root();
        let editor_paths = [
            "td-editor/Cargo.toml",
            "td-editor/Cargo.lock",
            "td-editor/.gitignore",
            "td-editor/clippy.toml",
            "td-editor/src/session.rs",
            "td-editor/src/io/file.rs",
            "td-editor/tests/replay.rs",
        ];
        // The editor's own commands ride beside the workspace suite, as
        // td-review's do: the builder's tests read every roster lock and
        // manifest, so a change to the editor's can red them. Since the
        // editor is a target recipe staged whole (td-editor-source), every
        // retained input is re-derived live (no local-source preflight) and
        // takes the static-link proof through recipe-checks, as td-taskmgr's.
        for path in editor_paths {
            let output = path_output(&root, path);
            assert!(
                output.contains("--workspace (builder/recipes/engine)")
                    && output.contains("--manifest-path td-editor/Cargo.toml"),
                "{path}: {output}"
            );
            assert!(!output.contains("local-source-roster"), "{path}: {output}");
            assert!(output.contains("td-builder check"), "{path}: {output}");
            assert!(output.contains("recipe-checks"), "{path}: {output}");
        }
        // Retained documentation still enters the staged tree, but that
        // identity is re-derived live (re #469 local-source-roster split), so
        // it selects nothing; DESIGN.md alone is excluded from staging too.
        let readme = path_output(&root, "td-editor/README.md");
        assert!(!readme.contains("local-source-roster"), "{readme}");
        assert!(!readme.contains("td-builder check"), "{readme}");
        let docs = path_output(&root, "td-editor/DESIGN.md");
        assert!(docs.contains("Selected checks: none"), "{docs}");
        let mut paths: Vec<String> = editor_paths.iter().map(|p| (*p).to_string()).collect();
        let targets = compute_selection(&root, &paths).targets;
        for target in ["check", "recipe-checks"] {
            assert!(targets.contains(&target.to_string()), "{targets:?}");
        }
        // An editor change also reaches the agent's file tools and their readers.
        let commands = cargo_test_cmds(&root, &paths).unwrap();
        let mut expected = cargo_test_cmds(&root, &["td-agent/Cargo.toml".into()]).unwrap();
        for command in gate_cmds() {
            if cmd_manifest_crate(&command) == Some("td-editor") && !expected.contains(&command) {
                expected.push(command);
            }
        }
        assert_eq!(
            commands.iter().collect::<std::collections::BTreeSet<_>>(),
            expected.iter().collect()
        );
        assert!(commands
            .iter()
            .any(|c| c.starts_with("cargo test --frozen ")));
        assert!(commands
            .iter()
            .any(|c| { c.starts_with("cargo clippy --frozen ") && c.contains("--all-targets") }));
        assert!(gate_locks().iter().any(|(lock, members)| {
            lock == "td-editor/Cargo.lock"
                && matches!(members, LockMembers::Roster { own, .. } if own == "td-editor")
        }));
        paths.push("builder/src/affected.rs".to_string());
        assert_eq!(cargo_test_cmds(&root, &paths).unwrap(), gate_cmds());
        assert!(compute_selection(&root, &paths)
            .targets
            .contains(&"check".to_string()));
        // The toolkit brings its consumers and their native fixtures. The
        // compositor and its other readers embed named toolkit files, so an
        // edit of another one leaves them out; its manifest does not.
        let source = "td-vt/src/reportable.rs";
        for (path, like, narrower) in [
            ("td-ui/src/window.rs", source, true),
            ("td-ui/tests/xkb.rs", source, true),
            ("td-ui/Cargo.toml", "td-widgets/Cargo.toml", false),
        ] {
            let comp = cargo_test_cmds(&root, &[like.to_string()]).unwrap();
            let toolkit = [path.to_string()];
            let targets = compute_selection(&root, &toolkit).targets;
            assert!(targets.contains(&"check".to_string()), "{path}");
            assert!(targets.contains(&"recipe-checks".to_string()), "{path}");
            let commands = cargo_test_cmds(&root, &toolkit).unwrap();
            let crates = |cmds: &[String]| {
                cmds.iter()
                    .filter_map(|c| cmd_manifest_crate(c))
                    .map(str::to_string)
                    .collect::<std::collections::BTreeSet<String>>()
            };
            let (toolkit, comp) = (crates(&commands), crates(&comp));
            assert!(toolkit.is_subset(&comp), "{path}: {toolkit:?}");
            assert_eq!(!toolkit.contains("td-compositor"), narrower, "{path}");
            assert!(comp.contains("td-compositor"), "{like}");
            for consumer in [
                "td-ui",
                "td-editor",
                "td-setup",
                "td-portal",
                "td-photo",
                "td-taskmgr",
                "td-news",
                "td-mail",
            ] {
                let manifest = format!("--manifest-path {consumer}/Cargo.toml");
                // Test and clippy, plus the native fixture where declared.
                assert_eq!(
                    commands.iter().filter(|c| c.contains(&manifest)).count(),
                    if matches!(consumer, "td-news" | "td-ui") {
                        2
                    } else {
                        3
                    },
                    "{path}: {consumer}"
                );
            }
            assert!(
                commands
                    .iter()
                    .filter(|c| c.contains("--workspace"))
                    .count()
                    == 2
            );
        }
        for path in [
            "td-editor-extra/src/main.rs",
            "td-editor/../td-sh/src/main.rs",
            "td-ui-extra/src/lib.rs",
            "td-ui/../td-sh/src/main.rs",
        ] {
            assert_eq!(
                cargo_test_cmds(&root, &[path.to_string()]).unwrap(),
                gate_cmds()
            );
            assert!(path_output(&root, path).contains("td-builder check check"));
        }
    }

    /// A td-crypto change selects the cargo-test preflight over td-crypto
    /// and all of its consumers through `crypto-cargo`, and the target
    /// gate; a document there selects nothing, as any other; a path that
    /// only looks like td-crypto's, or leaves it by `..`, keeps the full
    /// check.
    #[test]
    fn crypto_only_changes_run_crate_and_consumer_tests_and_the_https_recipe() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        if !roster.iter().any(|c| c.name == "td-crypto") {
            eprintln!("SKIP: td-crypto is not in the gate roster");
            return;
        }
        for path in [
            "td-crypto/src/lib.rs",
            "td-crypto/Cargo.toml",
            "td-crypto/Cargo.lock",
        ] {
            let output = path_output(&root, path);
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            for &krate in crate::crypto_policy::ADMITTED
                .iter()
                .filter(|name| **name != "td-tls-provider")
            {
                assert!(
                    output.contains(&format!("--manifest-path {krate}/Cargo.toml")),
                    "{path} selects no preflight over {krate}: {output}"
                );
                for action in ["test", "clippy"] {
                    let leg = format!(" gate-crates crypto-cargo {action} --manifest-path {krate}");
                    assert!(commands.iter().any(|c| c.contains(&leg)), "{path}: {leg}");
                }
            }
            assert!(
                output.contains("td-builder check check recipe-checks"),
                "{path}: {output}"
            );
            assert!(output.contains("recipe-checks scope"), "{path}: {output}");
            assert!(!output.contains("discovered crate"), "{path}: {output}");
        }
        let docs = path_output(&root, "td-crypto/TLS.md");
        assert!(docs.contains("Selected checks: none"), "{docs}");
        for path in ["td-crypto-x/src/lib.rs", "td-crypto/../td-sh/src/main.rs"] {
            assert!(
                path_output(&root, path).contains("td-builder check"),
                "{path}"
            );
        }
    }

    /// A td-tls-provider change, and a change to the td-primitives it reads,
    /// selects all the `crypto-cargo` legs,
    /// td-net's suite and the target gates that build td-net; its design
    /// document selects nothing.
    #[test]
    fn tls_provider_changes_run_its_wrapped_legs_and_td_net() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        if !roster.iter().any(|c| c.name == "td-tls-provider") {
            eprintln!("SKIP: td-tls-provider is not in the gate roster");
            return;
        }
        for path in [
            "td-tls-provider/src/lib.rs",
            "td-tls-provider/Cargo.toml",
            "td-tls-provider/Cargo.lock",
            "td-primitives/src/ec.rs",
        ] {
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            for &krate in crate::crypto_policy::ADMITTED {
                for action in ["test", "clippy"] {
                    let leg = format!(
                        " gate-crates crypto-cargo {action} --manifest-path {krate}/Cargo.toml"
                    );
                    assert!(commands.iter().any(|c| c.contains(&leg)), "{path}: {leg}");
                }
            }
            let output = path_output(&root, path);
            assert!(output.contains("td-builder check"), "{path}: {output}");
        }
        let docs = path_output(&root, "td-tls-provider/DESIGN.md");
        assert!(docs.contains("Selected checks: none"), "{docs}");
    }

    /// A td-source-scan change selects the cargo-test preflight over the crate
    /// and every consumer's confinement tests, and the target gates, since it
    /// is a source input of td-ssh's recipe.
    #[test]
    fn source_scan_changes_run_consumer_tests_and_the_target_gates() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        if !roster.iter().any(|c| c.name == "td-source-scan") {
            eprintln!("SKIP: td-source-scan is not in the gate roster");
            return;
        }
        for path in [
            "td-source-scan/src/lib.rs",
            "td-source-scan/Cargo.toml",
            "td-source-scan/Cargo.lock",
        ] {
            let output = path_output(&root, path);
            for krate in [
                "td-source-scan",
                "td-busd",
                "td-init",
                "td-jail",
                "td-login",
                "td-sh",
                "td-ssh",
                "td-svc",
                "td-util",
            ] {
                assert!(
                    output.contains(&format!("--manifest-path {krate}/Cargo.toml")),
                    "{path} selects no preflight over {krate}: {output}"
                );
            }
            assert!(output.contains("td-builder check"), "{path}: {output}");
            assert!(output.contains("recipe-checks scope"), "{path}: {output}");
        }
        for path in [
            "td-source-scan-x/src/lib.rs",
            "td-source-scan/../td-sh/src/main.rs",
        ] {
            assert!(
                path_output(&root, path).contains("td-builder check"),
                "{path}"
            );
        }
    }

    /// The premise of td-source-scan's arm: it is a dev-dependency of every crate
    /// that names it and a dependency of none, so no target artifact compiles it,
    /// and the one recipe naming it is td-ssh's, whose `cargo` reads it to resolve
    /// the lock. Another recipe staging it, or one building a consumer's tests,
    /// would need that arm revisited.
    #[test]
    fn source_scan_reaches_only_the_td_ssh_recipe() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let name = "td-source-scan";
        // The crate-name spelling too: `--extern td_source_scan=...` is how a
        // recipe compiling a consumer's tests would name it.
        let spellings = [name, "td_source_scan"];
        for krate in &roster {
            assert!(
                !krate.path_dependencies.iter().any(|d| d == name),
                "{} takes {name} as a dependency; only a dev-dependency keeps \
                 it out of every shipped binary",
                krate.name
            );
        }
        let mut recipes = Vec::new();
        collect_rs_recursive(&root.join("recipes/src"), &mut recipes);
        assert!(!recipes.is_empty());
        // `catalog.rs`'s test names every staged tree.
        let allowed = [
            root.join("recipes/src/recipes/td-ssh.rs"),
            root.join("recipes/src/catalog.rs"),
        ];
        for path in recipes.iter().filter(|path| !allowed.contains(path)) {
            let text = std::fs::read_to_string(path).unwrap();
            for spelling in spellings {
                assert!(
                    !text.contains(spelling),
                    "{} names {spelling}; revisit its affected-check mapping",
                    path.display()
                );
            }
        }
        for path in &allowed {
            let text = std::fs::read_to_string(path).unwrap();
            assert!(!text.contains("td_source_scan"), "{}", path.display());
        }
        let staged = std::fs::read_to_string(root.join("seed/local-source-roster.txt")).unwrap();
        let lines: Vec<&str> = staged.lines().filter(|l| l.contains(name)).collect();
        assert_eq!(lines.len(), 1, "{name} enters another recipe: {lines:?}");
        assert!(lines[0].starts_with("td-ssh-source "), "{lines:?}");
    }

    /// A recipe building any of these crates would need recipe-checks.
    #[test]
    fn host_tools_reach_no_recipe() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let mut recipes = Vec::new();
        collect_rs_recursive(&root.join("recipes/src"), &mut recipes);
        assert!(!recipes.is_empty());
        for path in recipes {
            let text = std::fs::read_to_string(&path).unwrap();
            for spelling in [
                "td-pinentry",
                "td_pinentry",
                "td-mta",
                "td_mta::",
                "td-header",
                "td_header",
                "td-mime",
                "td_mime",
                "td-postgres",
                "td_postgres",
                "td_mta_schema",
            ] {
                assert!(
                    !text.contains(spelling),
                    "{} names {spelling}; revisit its affected-check mapping",
                    path.display()
                );
            }
        }
        let staged = std::fs::read_to_string(root.join("seed/local-source-roster.txt")).unwrap();
        for name in [
            "td-pinentry",
            "td-mta",
            "td-header",
            "td-mime",
            "td-postgres",
            "td-nocloud",
        ] {
            assert!(!staged.contains(name), "{name} now enters a recipe closure");
        }
    }

    #[test]
    fn database_edits_keep_workspace_and_host_readers() {
        let root = repo_root();
        if !root.join("td-db-types/Cargo.toml").is_file() {
            return;
        }
        for path in [
            "td-db/src/lib.rs",
            "td-db-types/Cargo.toml",
            "td-db-plan/Cargo.lock",
            "td-db-client/src/lib.rs",
            "td-db-server/src/lib.rs",
        ] {
            let selection = compute_selection(&root, &[path.into()]);
            assert_eq!(selection.preflights, ["cargo-test"], "{path}");
            assert!(selection.targets.iter().any(|t| t == "check"), "{path}");
            assert!(
                selection.targets.iter().any(|t| t == "recipe-checks"),
                "{path}"
            );
        }
        {
            let path = "td-mta-schema/statements.tdb";
            let selection = compute_selection(&root, &[path.into()]);
            assert_eq!(selection.preflights, ["cargo-test"], "{path}");
            assert!(
                selection.targets.is_empty(),
                "{path}: {:?}",
                selection.targets
            );
        }
        let commands = cargo_test_cmds(&root, &["td-db-types/Cargo.toml".into()]).unwrap();
        let mut crates: Vec<_> = commands
            .iter()
            .filter_map(|c| cmd_manifest_crate(c))
            .collect();
        crates.sort_unstable();
        crates.dedup();
        assert_eq!(
            crates,
            [
                "td-db",
                "td-db-client",
                "td-db-plan",
                "td-db-server",
                "td-db-types",
                "td-forge",
                "td-mta",
                "td-mta-schema",
            ]
        );
        assert!(commands.iter().any(|c| c.contains("--workspace")));
        assert!(commands.iter().any(|c| is_format_check(c)));
        for other in [
            "td-mta-extra/src/lib.rs",
            "td-mta/../td-web/src/lib.rs",
            "td-web/src/lib.rs",
        ] {
            let mixed = compute_selection(
                &root,
                &["td-mta-schema/statements.tdb".into(), other.into()],
            );
            assert!(mixed.targets.iter().any(|t| t == "check"), "{other}");
        }
    }

    #[test]
    fn header_lexical_changes_run_shared_crate_and_mail_only() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            return;
        };
        if !roster.iter().any(|c| c.name == "td-header") {
            return;
        }
        for path in [
            "td-header/src/lib.rs",
            "td-header/Cargo.toml",
            "td-header/Cargo.lock",
        ] {
            let output = path_output(&root, path);
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            for name in ["td-header", "td-mime", "td-mta"] {
                for action in ["test", "clippy"] {
                    assert!(
                        commands.iter().any(|command| {
                            let leg = if name == "td-mta" {
                                format!(" gate-crates crypto-cargo {action} --manifest-path {name}")
                            } else {
                                format!("cargo {action} --frozen --manifest-path {name}/Cargo.toml")
                            };
                            command.contains(&leg)
                        }),
                        "{path}: {name}/{action}"
                    );
                }
            }
            assert!(
                commands
                    .iter()
                    .any(|command| command.contains("--workspace")),
                "{path}"
            );
            assert!(!output.contains("td-builder check"), "{path}: {output}");
            assert!(!output.contains("recipe-checks scope"), "{path}: {output}");
        }
        assert!(path_output(&root, "td-header/DESIGN.md").contains("Selected checks: none"));
        for path in ["td-header-x/src/lib.rs", "td-header/../td-sh/src/main.rs"] {
            assert!(
                path_output(&root, path).contains("td-builder check"),
                "{path}"
            );
        }
    }

    #[test]
    fn charset_paths_run_their_crate_td_web_and_its_recipe_checks() {
        let root = repo_root();
        if !root.join("td-charset/Cargo.toml").is_file() {
            return;
        }
        for path in [
            "td-charset/src/lib.rs",
            "td-charset/data/gb18030.bin",
            "td-charset/Cargo.toml",
            "td-charset/Cargo.lock",
        ] {
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            for action in ["test", "clippy"] {
                for manifest in ["td-charset", "td-web"] {
                    assert!(
                        commands.iter().any(|command| command.contains(&format!(
                            "cargo {action} --frozen --manifest-path {manifest}/Cargo.toml"
                        ))),
                        "{commands:?}"
                    );
                }
            }
            // td-web's recipe stages td-charset, so its edits reach the
            // target build.
            let output = path_output(&root, path);
            assert!(output.contains("td-builder check"), "{output}");
            assert!(output.contains("recipe-checks"), "{output}");
        }
        for path in [
            "td-charset-extra/src/lib.rs",
            "td-charset/../td-sh/src/main.rs",
        ] {
            assert!(path_output(&root, path).contains("td-builder check"));
        }
    }

    /// td-web stages td-adblock and compiles its pinned lists in, so an
    /// edit to the crate or its data runs its own legs and td-web's, and
    /// td-web's recipe checks, and not every crate's.
    #[test]
    fn adblock_paths_run_their_crate_td_web_and_its_recipe_checks() {
        let root = repo_root();
        if !root.join("td-adblock/Cargo.toml").is_file() {
            return;
        }
        for path in [
            "td-adblock/src/filters.rs",
            "td-adblock/data/easylist.txt",
            "td-adblock/Cargo.toml",
            "td-adblock/Cargo.lock",
        ] {
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            for action in ["test", "clippy"] {
                for manifest in ["td-adblock", "td-web"] {
                    assert!(
                        commands.iter().any(|command| command.contains(&format!(
                            "cargo {action} --frozen --manifest-path {manifest}/Cargo.toml"
                        ))),
                        "{commands:?}"
                    );
                }
            }
            assert!(
                !commands
                    .iter()
                    .any(|command| command.contains("--manifest-path td-sh/Cargo.toml")),
                "{commands:?}"
            );
            // Mapped as a shared library, its recipe checks a target of
            // their own, not the fallback for a crate only discovered.
            let output = path_output(&root, path);
            assert!(output.contains("td-builder check"), "{output}");
            assert!(output.contains("check check recipe-checks"), "{output}");
            assert!(!output.contains("discovered crate"), "{output}");
        }
    }

    #[test]
    fn script_paths_run_browser_and_mail_consumers_and_the_package_check() {
        let root = repo_root();
        if !root.join("td-mta/Cargo.toml").is_file() {
            eprintln!("SKIP: builder-only sandbox has no mail sources");
            return;
        }
        let roster = discover_gate_crates(&root).unwrap();
        let readers = crate_readers(&root, &roster).unwrap();
        let consumers = readers
            .iter()
            .find(|(name, _)| name == "td-ecma-regex")
            .unwrap();
        assert_eq!(
            consumers.1,
            ["td-js"],
            "td-ecma-regex gained a reader, revisit its routing"
        );
        let chains: &[(&str, &[&str])] = &[
            ("td-web-content", &["td-web", "td-web-site"]),
            ("td-js-web", &["td-web"]),
            ("td-js", &["td-js-web", "td-web"]),
            ("td-ecma-regex", &["td-js", "td-js-web", "td-web"]),
            ("td-nfc", &["td-js", "td-js-web", "td-web", "td-mime"]),
            (
                "td-unicode",
                &[
                    "td-ecma-regex",
                    "td-js",
                    "td-js-web",
                    "td-web",
                    "td-mime",
                    "td-page",
                    "td-mail",
                    "td-web-site",
                ],
            ),
        ];
        for &(name, readers) in chains {
            assert!(roster.iter().any(|krate| krate.name == name));
            for leaf in ["src/lib.rs", "Cargo.toml", "Cargo.lock"] {
                let path = format!("{name}/{leaf}");
                let commands = cargo_test_cmds(&root, std::slice::from_ref(&path)).unwrap();
                for action in ["test", "clippy"] {
                    for krate in std::iter::once(name).chain(readers.iter().copied()) {
                        assert!(
                            commands.iter().any(|command| command.contains(&format!(
                                "cargo {action} --frozen --manifest-path {krate}/Cargo.toml"
                            ))),
                            "{commands:?}"
                        );
                    }
                    if readers.contains(&"td-mime") {
                        let leg = format!(
                            " gate-crates crypto-cargo {action} --manifest-path td-mta/Cargo.toml"
                        );
                        assert!(
                            commands.iter().any(|command| command.contains(&leg)),
                            "{commands:?}"
                        );
                    }
                }
                let output = path_output(&root, &path);
                assert!(
                    output.contains("check check recipe-checks"),
                    "{path}: {output}"
                );
                assert!(!output.contains("discovered crate"), "{path}: {output}");
            }
            assert!(
                path_output(&root, &format!("{name}/DESIGN.md")).contains("Selected checks: none")
            );
            for path in [
                format!("{name}-x/src/lib.rs"),
                format!("{name}/../td-sh/src/main.rs"),
            ] {
                assert!(path_output(&root, &path).contains("td-builder check"));
            }
        }
    }

    /// The PDF reader, its painter and its viewer reach the `pdf` package: an
    /// edit to any runs its crate's legs and its readers', each crate's own
    /// readers following it down the chain, and the recipe checks that
    /// build the viewer, but boots nothing on the branch.
    #[test]
    fn pdf_paths_run_their_crates_readers_and_the_package_check() {
        let root = repo_root();
        if !root.join("td-pdf-paint/Cargo.toml").is_file() {
            return;
        }
        let chains: &[(&str, &[&str])] = &[
            ("td-pdf", &["td-pdf", "td-pdf-paint", "td-pdf-view"]),
            ("td-pdf-paint", &["td-pdf-paint", "td-pdf-view"]),
            ("td-pdf-view", &["td-pdf-view"]),
        ];
        for (krate, legs) in chains {
            for file in ["src/lib.rs", "Cargo.toml", "Cargo.lock"] {
                let path = format!("{krate}/{file}");
                let commands = cargo_test_cmds(&root, &[path.clone()]).unwrap();
                for leg in *legs {
                    assert!(
                        commands.iter().any(|command| command.contains(&format!(
                            "cargo test --frozen --manifest-path {leg}/Cargo.toml"
                        ))),
                        "{path}: {leg}: {commands:?}"
                    );
                }
                let output = path_output(&root, &path);
                let targets = output
                    .lines()
                    .find(|line| line.trim_start().starts_with("td-builder check "))
                    .unwrap_or_default();
                assert!(targets.contains("recipe-checks"), "{path}: {output}");
                assert!(
                    !targets.contains(crate::integration::GOAL),
                    "{path}: {output}"
                );
            }
            let design = format!("{krate}/DESIGN.md");
            assert!(path_output(&root, &design).contains("Selected checks: none"));
        }
        for path in [
            "td-pdf-paints/src/lib.rs",
            "td-pdf-paint/../td-sh/src/main.rs",
        ] {
            assert!(
                path_output(&root, path).contains("td-builder check"),
                "{path}"
            );
        }
    }

    #[test]
    fn mime_paths_run_shared_and_mail_consumers_only() {
        let root = repo_root();
        if !root.join("td-mime/Cargo.toml").is_file() {
            return;
        }
        for path in [
            "td-mime/src/lib.rs",
            "td-mime/Cargo.toml",
            "td-mime/Cargo.lock",
        ] {
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            for action in ["test", "clippy"] {
                assert!(commands.iter().any(|command| command.contains(&format!(
                    "cargo {action} --frozen --manifest-path td-mime/Cargo.toml"
                ))));
                assert!(commands.iter().any(|command| command.contains(&format!(
                    " gate-crates crypto-cargo {action} --manifest-path td-mta/Cargo.toml"
                ))));
            }
            let output = path_output(&root, path);
            assert!(!output.contains("td-builder check"), "{output}");
            assert!(!output.contains("recipe-checks scope"), "{output}");
        }
        assert!(path_output(&root, "td-mime/DESIGN.md").contains("Selected checks: none"));
        for path in ["td-mime-extra/src/lib.rs", "td-mime/../td-sh/src/main.rs"] {
            assert!(path_output(&root, path).contains("td-builder check"));
        }
    }

    #[test]
    fn mail_only_changes_run_host_tests_and_lints() {
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        if !roster.iter().any(|c| c.name == "td-mta") {
            return;
        }
        // No other crate reads td-mta, so its changes select only its own
        // commands and the workspace checks.
        for path in [
            "td-mta/src/main.rs",
            "td-mta/src/format/mod.rs",
            "td-mta/src/lib.rs",
            "td-mta/tests/rust_alloc_probe.rs",
        ] {
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            assert_eq!(
                commands
                    .iter()
                    .filter_map(|cmd| cmd_manifest_crate(cmd))
                    .count(),
                2,
                "{path}: {commands:?}"
            );
            assert!(commands.first().is_some_and(|c| is_format_check(c)));
            for action in ["test", "clippy"] {
                assert!(commands.iter().any(|c| c.contains(&format!(
                    " gate-crates crypto-cargo {action} --manifest-path td-mta/Cargo.toml"
                ))));
            }
            let output = path_output(&root, path);
            assert!(output.contains("--manifest-path td-mta/Cargo.toml"));
            assert!(output.contains("--workspace"), "{output}");
            assert!(!output.contains("td-builder check"), "{output}");
            assert!(!output.contains("discovered crate"), "{output}");
        }
        // Any of these also takes the workspace legs, as any read crate's does.
        for path in [
            "td-mta/src/postgres_schema.rs",
            "td-mta/src/postgres_mail.sql",
            "td-mta/Cargo.toml",
            "td-mta/Cargo.lock",
        ] {
            let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
            let mut crates: Vec<&str> = commands
                .iter()
                .filter_map(|c| cmd_manifest_crate(c))
                .collect();
            crates.sort_unstable();
            crates.dedup();
            assert_eq!(crates, ["td-mta"], "{path}");
            assert!(commands.iter().any(|c| is_workspace_cmd(c)), "{path}");
            assert_ne!(commands, gate_cmds(), "{path}");
            let output = path_output(&root, path);
            assert!(!output.contains("td-builder check"), "{output}");
            assert!(!output.contains("discovered crate"), "{output}");
        }
        for path in ["td-mta-extra/src/main.rs", "td-mta/../td-sh/src/main.rs"] {
            assert_eq!(
                cargo_test_cmds(&root, &[path.to_string()]).unwrap(),
                gate_cmds()
            );
            assert!(path_output(&root, path).contains("td-builder check"));
        }
        let mixed = cargo_test_cmds(
            &root,
            &[
                "td-mta/src/lib.rs".to_string(),
                "builder/src/crypto_isolated.rs".to_string(),
            ],
        )
        .unwrap();
        assert_eq!(mixed, gate_cmds());
        let crypto = cargo_test_cmds(&root, &["td-crypto/src/lib.rs".to_string()]).unwrap();
        assert!(crypto.iter().any(|c| c.contains("--workspace")));
        assert!(crypto
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-mta")));
    }

    #[test]
    fn mail_source_graph_changes_restore_all_coverage() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-mail-graph").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        for name in MAIL_EDGES.iter().copied().chain(["td-mta", "td-authd"]) {
            let base = root.join(name);
            std::fs::create_dir_all(base.join("src")).unwrap();
            let manifest = if crate::crypto_policy::admitted(name) {
                std::fs::read(repo_root().join(name).join("Cargo.toml")).unwrap()
            } else {
                format!("[package]\nname = \"{name}\"\n").into_bytes()
            };
            std::fs::write(base.join("Cargo.toml"), manifest).unwrap();
            std::fs::write(base.join("src/lib.rs"), "").unwrap();
        }
        let changed = ["td-mta/src/lib.rs".to_string()];
        let all = cargo_test_cmds_all(&root).unwrap();
        let narrow = cargo_test_cmds(&root, &changed).unwrap();
        assert!(narrow.iter().any(|cmd| is_workspace_cmd(cmd)));
        assert_ne!(narrow, all);
        // These fixture sources have no computed includes. The server
        // edge must survive first-hop narrowing without any path hint.
        let commands = cargo_test_cmds(&root, &["td-db-server/src/lib.rs".into()]).unwrap();
        assert!(
            commands
                .iter()
                .any(|c| cmd_manifest_crate(c) == Some("td-mta")),
            "{commands:?}"
        );
        // So does the mail client's, but not what the client is made of.
        std::fs::write(
            root.join("td-mail/Cargo.toml"),
            "[package]\nname = \"td-mail\"\n[dependencies]\ntd-json = { path = \"../td-json\" }\n\
             td-authd = { path = \"../td-authd\" }\n",
        )
        .unwrap();
        for (changed, runs) in [("td-mail/src/lib.rs", true), ("td-authd/src/lib.rs", false)] {
            let commands = cargo_test_cmds(&root, &[changed.into()]).unwrap();
            let ran = |name| commands.iter().any(|c| cmd_manifest_crate(c) == Some(name));
            assert!(ran("td-mail"), "{changed}: {commands:?}");
            assert_eq!(ran("td-mta"), runs, "{changed}: {commands:?}");
        }
        // A diagnostic string also counts as an edge in the conservative graph.
        std::fs::write(
            root.join("td-mta/src/lib.rs"),
            "const DOMAIN: &[u8] = b\"td-authd/credential/v1\\0\";\n",
        )
        .unwrap();
        assert_eq!(cargo_test_cmds(&root, &changed).unwrap(), all);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn forge_checks_keep_the_consumer_and_require_the_exact_graph() {
        let root = repo_root();
        if !root.join("td-forge/Cargo.toml").is_file() {
            return;
        }
        let roster = discover_gate_crates(&root).unwrap();
        let readers = crate_readers(&root, &roster).unwrap();
        for (name, edges) in FORGE_EDGES {
            let actual: Vec<_> = readers
                .iter()
                .filter(|(_, cs)| cs.iter().any(|c| c == name))
                .map(|(n, _)| n)
                .collect();
            assert!(pinned_edges(&readers, name, edges), "{name}: {actual:?}");
        }
        let git = "td-git/src/pack.rs".to_string();
        let forge = "td-forge/src/main.rs".to_string();
        for paths in [
            vec![git.clone()],
            vec![forge.clone(), git.clone()],
            vec![git.clone(), forge.clone()],
            vec![git.clone(), forge.clone(), "td-forge/DESIGN.md".into()],
        ] {
            let commands = cargo_test_cmds(&root, &paths).unwrap();
            assert_eq!(commands.len(), 7, "{commands:?}");
            assert!(commands
                .iter()
                .any(|c| c.contains("td-forge/Cargo.toml") && c.ends_with(" --bins")));
            assert!(commands.iter().any(|c| is_format_check(c)));
            assert!(commands
                .iter()
                .any(|c| c.contains("td-forge/Cargo.toml") && c.contains("--include-ignored")));
            assert!(commands
                .iter()
                .any(|c| c.contains("no-std --manifest-path td-git/Cargo.toml")));
            assert!(!commands.iter().any(|c| c.contains("--workspace")));
        }
        for path in ["td-forge/src/main.rs", "td-forge/tests/client.rs"] {
            let single = cargo_test_cmds(&root, &[path.into()]).unwrap();
            assert_eq!(single.len(), 4, "{path}");
            assert!(single.iter().any(|c| c.ends_with(" --bins")));
            assert!(!single.iter().any(|c| c.contains("--workspace")));
        }
        for path in [
            "td-git/Cargo.toml",
            "td-forge/Cargo.lock",
            "td-forge/forge.tdb",
            "td-forge/src/gone.rs",
            "td-forge/schema/v3.tdb",
            "builder/src/main.rs",
            "td-review/src/land.rs",
        ] {
            let commands = cargo_test_cmds(&root, &[forge.clone(), path.into()]).unwrap();
            assert!(commands.iter().any(|c| c.contains("--workspace")), "{path}");
        }
        let all = cargo_test_cmds_all(&root).unwrap();
        let mut memo = ReaderGraphMemo::default();
        memo.graph(&root, &roster).unwrap();
        let select = |memo: &mut ReaderGraphMemo| {
            super::cargo_test_cmds(
                &allocation::Alloc::UNLIMITED,
                Some(memo),
                &root,
                std::slice::from_ref(&git),
            )
            .map(lines)
            .unwrap()
        };
        memo.graph.recipe_definitions = true;
        assert_eq!(select(&mut memo), all);
        memo.graph.recipe_definitions = false;
        memo.graph.evaluator_readers.push("td-forge".into());
        assert_eq!(select(&mut memo), all);
        memo.graph.evaluator_readers.retain(|s| s != "td-forge");
        memo.graph
            .readers
            .push(("td-new".into(), vec!["td-git".into()]));
        assert_eq!(select(&mut memo), all);
    }

    #[test]
    fn postgres_paths_reach_the_mail_consumers_only() {
        let root = repo_root();
        if !root.join("td-postgres/Cargo.toml").is_file() {
            return;
        }
        for path in [
            "td-postgres/src/lib.rs",
            "td-postgres/Cargo.toml",
            "td-postgres/Cargo.lock",
        ] {
            let commands = cargo_test_cmds(&root, &[path.into()]).unwrap();
            for name in ["td-postgres", "td-mta"] {
                assert!(
                    commands.iter().any(|c| cmd_manifest_crate(c) == Some(name)),
                    "{path} missing {name}"
                );
            }
            let output = path_output(&root, path);
            assert!(!output.contains("td-builder check"), "{output}");
        }
        assert!(path_output(&root, "td-postgres/DESIGN.md").contains("Selected checks: none"));
        for path in [
            "td-postgres-extra/src/lib.rs",
            "td-postgres/../td-sh/src/main.rs",
        ] {
            assert!(path_output(&root, path).contains("td-builder check"));
        }
    }

    #[test]
    fn shared_network_sources_reach_both_services_and_gateway_fixtures_stay_separate() {
        let root = repo_root();
        if !root.join("td-https/Cargo.toml").is_file() {
            return;
        }
        // gzip also reaches mail indirectly. Only the gateway has the
        // direct source mount in its ACME fixture.
        let roster = discover_gate_crates(&root).unwrap();
        let readers = crate_readers(&root, &roster).unwrap();
        let (_, gzip) = readers
            .iter()
            .find(|(name, _)| name == "td-inflate")
            .unwrap();
        assert!(gzip.iter().any(|reader| reader == "td-https"));
        assert!(!gzip.iter().any(|reader| reader == "td-mta"));
        for path in [
            "td-transport/src/lib.rs",
            "td-h1/src/response.rs",
            "td-http/src/lib.rs",
            "td-acme/src/lib.rs",
            "td-https/src/main.rs",
            "td-https/tests/acme_protocol.rs",
        ] {
            let commands = cargo_test_cmds(&root, &[path.into()]).unwrap();
            let shared = !path.starts_with("td-https/");
            for action in ["test", "clippy"] {
                let selects = |name: &str| {
                    let leg = format!(
                        " gate-crates crypto-cargo {action} --manifest-path {name}/Cargo.toml"
                    );
                    commands.iter().any(|command| command.contains(&leg))
                };
                assert!(selects("td-https"), "{path}: {action}");
                assert_eq!(selects("td-mta"), shared, "{path}: {action}");
            }
        }
    }

    #[test]
    fn gateway_source_inputs_reach_the_static_check() {
        let root = repo_root();
        let roster = std::fs::read_to_string(root.join("seed/local-source-roster.txt")).unwrap();
        let trees = roster
            .lines()
            .find_map(|line| line.strip_prefix("td-https-source td-https "))
            .expect("the gateway must have its own source tree");
        for tree in trees.split(',').chain(["td-https"]) {
            let path = format!("{tree}/Cargo.toml");
            let selection = compute_selection(&root, &[path.clone()]);
            assert!(selection.targets.iter().any(|t| t == "check"), "{path}");
            assert!(
                selection.preflights.iter().any(|p| p == "cargo-test"),
                "{path}"
            );
            assert!(
                selection.targets.iter().any(|t| t == "recipe-checks"),
                "{path}"
            );
        }
        if let Ok(roster) = discover_gate_crates(&root) {
            if roster.iter().any(|krate| krate.name == "td-header") {
                let readers = crate_readers(&root, &roster).unwrap();
                let clients = readers
                    .iter()
                    .find(|(name, _)| name == "td-postgres")
                    .unwrap();
                assert_eq!(clients.1, ["td-mta"]);
                let consumers = readers
                    .iter()
                    .find(|(name, _)| name == "td-header")
                    .map(|(_, consumers)| consumers.as_slice())
                    .unwrap_or_default();
                assert_eq!(
                    consumers,
                    ["td-mime", "td-mta"],
                    "td-header gained a reader; revisit its affected-check mapping"
                );
            }
        }
        let nfc_root = repo_root();
        if nfc_root.join("td-mta/Cargo.toml").is_file() {
            let roster = discover_gate_crates(&nfc_root).unwrap();
            assert!(roster.iter().any(|krate| krate.name == "td-nfc"));
            let readers = crate_readers(&nfc_root, &roster).unwrap();
            let consumers = readers
                .iter()
                .find(|(name, _)| name == "td-nfc")
                .map(|(_, consumers)| consumers.as_slice())
                .unwrap();
            assert_eq!(
                consumers,
                ["td-js", "td-mime", "td-mta"],
                "td-nfc gained a reader; revisit its affected-check mapping"
            );
            let consumers = readers
                .iter()
                .find(|(name, _)| name == "td-unicode")
                .map(|(_, consumers)| consumers.as_slice())
                .unwrap();
            assert_eq!(
                consumers,
                [
                    "td-ecma-regex",
                    "td-js",
                    "td-mime",
                    "td-page",
                    "td-sh-syntax"
                ],
                "td-unicode gained a reader; revisit its affected-check mapping"
            );
            let consumers = readers
                .iter()
                .find(|(name, _)| name == "td-mime")
                .map(|(_, consumers)| consumers.as_slice())
                .unwrap();
            assert_eq!(
                consumers,
                ["td-mta"],
                "td-mime gained a reader; revisit its affected-check mapping"
            );
            if roster.iter().any(|krate| krate.name == "td-pdf") {
                let readers_of = |krate: &str| {
                    readers
                        .iter()
                        .find(|(name, _)| name == krate)
                        .map(|(_, consumers)| consumers.as_slice())
                        .unwrap_or_default()
                };
                assert_eq!(
                    readers_of("td-pdf"),
                    ["td-pdf-paint", "td-pdf-view"],
                    "td-pdf gained a reader; revisit its affected-check mapping"
                );
                assert_eq!(
                    readers_of("td-pdf-paint"),
                    ["td-pdf-view"],
                    "td-pdf-paint gained a reader; revisit its affected-check mapping"
                );
                assert!(
                    readers_of("td-pdf-view").is_empty(),
                    "td-pdf-view gained a reader; revisit its affected-check mapping"
                );
            }
        } else {
            eprintln!("SKIP: builder-only sandbox has no mail sources");
        }
    }

    /// The rendered line and the executed list come from one call, so the dry
    /// run cannot advertise a command the run will not issue.
    #[test]
    fn the_printed_cargo_line_matches_what_would_run() {
        let root = repo_root();
        let changed = vec!["td-review/src/land.rs".to_string()];
        let line = preflight_cmd(&root, "cargo-test", &changed).unwrap_or_default();
        let Ok(ran) = cargo_test_cmds(&root, &changed) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let running: Vec<&str> = ran.iter().filter_map(|c| cmd_manifest_crate(c)).collect();
        assert!(!running.is_empty(), "nothing would run: {line:?}");
        // Both directions, over EVERY crate the full table names. The "names
        // each one that runs" half is vacuous on its own: a render that printed
        // every roster manifest would satisfy it, and printing a command the
        // preflight will not run is exactly the lie this test exists to catch.
        for cmd in gate_cmds() {
            let Some(krate) = cmd_manifest_crate(&cmd) else {
                continue;
            };
            let manifest = format!("--manifest-path {krate}/Cargo.toml");
            assert_eq!(
                line.contains(&manifest),
                running.contains(&krate),
                "{line:?} disagrees with what would run about {krate}"
            );
        }
        // The workspace suite rides every narrowed run, and the line says so.
        assert!(line.contains("--workspace"), "{line:?}");
        // …and the unnarrowed line is unchanged from what it always printed.
        let full = preflight_cmd(
            &root,
            "cargo-test",
            &["builder/src/affected.rs".to_string()],
        )
        .unwrap_or_default();
        assert!(full.starts_with(
            "  rustfmt --check (every Rust file) + cargo test + clippy --frozen --workspace (builder/recipes/engine) + --manifest-path "
        ));
        // Every gated crate by name rather than one pinned spelling of the
        // whole line: the roster is derived now, so an expectation that listed
        // it would be the central table this change removed, in a test's
        // clothes. The declared `test-args` are checked because they are the
        // one part a crate can change without changing the set.
        for krate in gate_roster() {
            let manifest = format!("--manifest-path {}/Cargo.toml", krate.name);
            assert!(full.contains(&manifest), "{full:?} omits {}", krate.name);
        }
        assert!(
            full.contains("--manifest-path td-review/Cargo.toml -- --include-ignored"),
            "{full:?} lost td-review's declared test args"
        );
    }

    /// Staging leaves `TESTS_EXCLUDED_TREES`' integration tests out, so
    /// nothing a target build or recipe check reads may come from them: no
    /// test target, build script or `tests` path in the manifest, no embed
    /// or path module from the rest of the tree into `tests/`, no embed
    /// whose path is computed or conditional, and no recipe, shared recipe
    /// module, recipe fixture or check body naming them.
    #[test]
    fn trees_staged_without_tests_build_nothing_from_them() {
        use std::fs;
        use td_engine::embed_scan::{
            code_embed_literals, has_computed_embed, normalize_join, strip_comments,
        };
        fn walk(dir: &Path, skip: &[&str], out: &mut Vec<PathBuf>) {
            for entry in fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_str().unwrap().to_string();
                if skip.contains(&name.as_str()) {
                    continue;
                }
                if path.is_dir() {
                    walk(&path, &[], out);
                } else if name.ends_with(".rs") {
                    out.push(path);
                }
            }
        }
        let root = repo_root();
        for tree in td_engine::local_source::TESTS_EXCLUDED_TREES {
            let manifest = fs::read_to_string(root.join(tree).join("Cargo.toml")).unwrap();
            for line in manifest.lines().map(manifest_line) {
                // Spacing and quoting do not hide a key or a table.
                let flat: String = line
                    .chars()
                    .filter(|c| !c.is_whitespace() && !matches!(c, '"' | '\''))
                    .collect();
                assert!(
                    !flat.contains("[[test]]")
                        && !flat.contains("tests")
                        && !flat.starts_with("build=")
                        && !flat.contains(".build="),
                    "{tree}/Cargo.toml: {line}"
                );
            }
            assert!(
                !root.join(tree).join("build.rs").exists(),
                "{tree}/build.rs"
            );
            let mut files = Vec::new();
            walk(&root.join(tree), &["tests", "target"], &mut files);
            assert!(!files.is_empty(), "{tree} has sources");
            let tests = format!("{tree}/tests");
            for file in files {
                let rel = file.strip_prefix(&root).unwrap();
                let dir = rel.parent().unwrap().to_str().unwrap();
                let code = strip_comments(&fs::read_to_string(&file).unwrap());
                assert!(!has_computed_embed(&code), "{}", rel.display());
                // A conditional path module is a literal the embed scan
                // does not read.
                for (at, _) in code.match_indices("cfg_attr") {
                    let span = code[at..].split(']').next().unwrap();
                    assert!(!span.contains("path"), "{}: {span}", rel.display());
                }
                for (_, literal) in code_embed_literals(&code) {
                    let target = normalize_join(dir, &literal).unwrap_or_default();
                    assert!(
                        !target.is_empty() && !target.starts_with(&tests),
                        "{} embeds {literal}",
                        rel.display()
                    );
                }
            }
            // Recipe definitions, their shared modules and fixtures, and
            // the evaluator's check bodies, up to each file's own tests.
            let mut recipes = Vec::new();
            walk(&root.join("recipes/src"), &[], &mut recipes);
            for file in recipes {
                let text = fs::read_to_string(&file).unwrap();
                let shipped = text.split("\nmod tests {").next().unwrap();
                assert!(
                    !shipped.contains(&tests),
                    "{} names {tests}",
                    file.display()
                );
            }
        }
    }

    /// The real roster's coupling: every crate that runs a td-builder or
    /// reads the builder's files is found, and so is a crate whose scan is
    /// incomplete or that reads one of those; the join socket's path and
    /// the pinned bare `"builder"` literals couple nothing.
    #[test]
    fn crates_that_run_or_read_the_builder_are_coupled() {
        let root = repo_root();
        let coupled = builder_coupled(
            &allocation::Alloc::UNLIMITED,
            &root,
            &mut ReaderGraphMemo::default(),
        )
        .expect("the roster and its reader graph read");
        for name in [
            "td-agent",
            "td-firstboot",
            "td-forge",
            "td-image-transfer",
            "td-infra",
            "td-mta",
            "td-update",
            "td-vm",
        ] {
            assert!(
                coupled.iter().any(|c| c == name),
                "{name} runs or reads the builder"
            );
        }
        for name in ["td-authd", "td-ui"] {
            assert!(
                coupled.iter().any(|c| c == name),
                "{name} reads a coupled crate"
            );
        }
        for name in [
            "td-std",
            "td-primitives",
            "td-js",
            "td-vt",
            "td-widgets",
            "td-boot",
            "td-db-server",
        ] {
            assert!(
                !coupled.iter().any(|c| c == name),
                "{name} names no builder file"
            );
        }
        assert!(may_couple_builder(
            "td-x",
            "Path::new(\"builder\").join(\"src\")"
        ));
        assert!(may_couple_builder(
            "td-x",
            "concat!(\"../build\", \"er/src/x.rs\")"
        ));
        assert!(may_couple_builder(
            "td-x",
            "include!(\"../../builder/src/x.rs\")"
        ));
        assert!(!may_couple_builder("td-x", "a builder pattern"));
        assert!(may_couple_builder(
            "td-x",
            "concat!(env!(\"CARGO_MANIFEST_DIR\"), \"/../buil\", \"der/src/x.rs\")"
        ));
        assert!(may_couple_builder(
            "td-x",
            "[\"../buil\", \"der/src/x.rs\"].concat()"
        ));
        // A quote char literal or an escaped quote earlier keeps the
        // literals paired.
        assert!(may_couple_builder(
            "td-x",
            "let q = '\"'; let e = \"\\\"\"; [\"../buil\", \"der/src/x.rs\"].concat()"
        ));
        assert!(may_couple_builder(
            "td-x",
            "r#\"a \" b\"#; [\"../buil\", \"der/src/x.rs\"].concat()"
        ));
        assert!(may_couple_builder("td-x", "\"/run/td-builder-joinx\""));
        assert!(may_couple_builder("td-x", "\"/run/td-builder-join/../x\""));
        assert!(!may_couple_builder(
            "td-x",
            "Path::new(\"/run/td-builder-join\")"
        ));
        assert!(!may_couple_builder(
            "td-compositor",
            "(\"builder\", \"SETTINGS\", LaunchRequest::Settings),"
        ));
        assert!(may_couple_builder(
            "td-compositor",
            "(\"builder\", \"SETTINGS\", LaunchRequest::Settings),\n\"builder\""
        ));
    }

    /// The items of affected.rs that judge, record or key a preflight
    /// verdict; with `verdict_journal.rs`, the sources
    /// `PREFLIGHT_RECORDER_DIGEST` pins. Selection and narrowing are left
    /// out: they decide only what this run reuses, never what it records.
    const PREFLIGHT_RECORDER: &[&str] = &[
        "const SHARED_PREFLIGHT_BYTES",
        "const PREFLIGHT_PASS",
        "const PREFLIGHT_FAIL",
        "enum CargoAction",
        "struct CargoLeg",
        "impl CargoLeg",
        "fn cargo_test_cmds_all",
        "fn add_clippy_cmds",
        "const CLIPPY_LINT_ARGS",
        "fn crate_cargo_command",
        "fn crate_test_command",
        "fn preflight_line",
        "struct Mode",
        "impl From<bool> for Mode",
        "fn run_cargo_groups_on",
        "fn step_view",
        "fn told",
        "fn red_lines",
        "fn canonical_preflight",
        "const PREFLIGHT_INDEX",
        "fn preflight_git",
        "fn content_tree",
        "fn loaded_digest",
        "const PREFLIGHT_PATH_TOOLS",
        "struct PreflightHost",
        "fn reported_engine_fingerprint",
        "fn preflight_host",
        "fn run_cargo_captured",
        "fn shell_quote",
        "fn elf_loaded_digest",
        "fn hash_file_range",
        "fn git_index_path",
        "fn git_object_name",
        "struct Vouchers",
        "impl Vouchers",
        "fn engine_keyed_line",
        "fn builder_coupled",
        "fn may_couple_builder",
        "fn cleared_engine_keyed",
        "fn each_crate_dir_named",
        "fn crate_reader_scope_inputs",
        "fn record_cargo",
        "fn fixture_units",
        "fn native_compositor",
    ];

    /// An engine-keyed pass is shared by every builder with the same
    /// engine, so the host-only code that writes it is keyed by its
    /// sources: a change to one fails here until the pin moves with it.
    #[test]
    fn the_preflight_recorder_digest_is_pinned() {
        let root = repo_root();
        let text = std::fs::read_to_string(root.join("builder/src/affected.rs")).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let mut h = crate::sha256::Sha256::new();
        for item in PREFLIGHT_RECORDER {
            let starts: Vec<usize> = (0..lines.len())
                .filter(|&i| {
                    let line = lines[i].strip_prefix("pub(crate) ").unwrap_or(lines[i]);
                    line.strip_prefix(item)
                        .is_some_and(|rest| rest.starts_with([':', '(', '<', ' ']))
                })
                .collect();
            assert_eq!(starts.len(), 1, "{item} is one item of affected.rs");
            let start = starts[0];
            let end = if lines[start].ends_with(';') {
                start
            } else {
                (start..lines.len()).find(|&i| lines[i] == "}").unwrap()
            };
            for line in &lines[start..=end] {
                h.update(line.as_bytes());
                h.update(b"\n");
            }
        }
        for file in [
            "builder/src/verdict_journal.rs",
            "builder/src/affected/source_reads.rs",
            "builder/src/affected/step_keys.rs",
            "builder/src/affected/crate_view.rs",
            "builder/src/forge_manifest.rs",
        ] {
            h.update(&std::fs::read(root.join(file)).unwrap());
        }
        let digest = crate::sha256::to_base16(&h.finalize());
        assert_eq!(
            PREFLIGHT_RECORDER_DIGEST, digest,
            "the preflight recorder changed: review that its verdicts stay sound \
             for every builder sharing its engine, then pin this digest"
        );
    }

    /// A plain Cargo leg of an uncoupled crate is journaled under the
    /// builders' engine fingerprints: a runner whose bytes change but which
    /// reports the same fingerprint keeps its pass, as does an edit under
    /// `builder/`, while a coupled crate's leg, keyed by the builders'
    /// bytes, runs again. A runner reporting another fingerprint or none,
    /// a forced red, or an edit the crate reads runs the leg again.
    #[test]
    fn an_uncoupled_cargo_leg_survives_builder_changes_its_engine_does_not_see() {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;
        let tmp = crate::test_temp::TempDir::new("engine-keyed").unwrap();
        let root = tmp.join("repo");
        let shared = tmp.join("shared");
        for dir in [
            ".cargo",
            "target/release",
            "../out",
            "builder/src",
            "td-js/src",
            "td-dep/src",
            "td-cpl/src",
        ] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        if !git_ok(&root, &["init", "-q"]) || preflight_host(&root).is_none() {
            eprintln!("SKIP: missing git or host toolchain");
            return;
        }
        fs::write(root.join(".gitignore"), "target/\n").unwrap();
        fs::write(root.join(".cargo/config.toml"), "").unwrap();
        fs::write(root.join("builder/src/x.rs"), "").unwrap();
        fs::write(root.join("td-dep/src/lib.rs"), "").unwrap();
        // Each probe counts its runs beside the checkout. A red one exits:
        // what reads this output takes a failed test for one of ours.
        let out = tmp.join("out");
        let out = out.display();
        let probe = |name: &str, extra: &str| {
            format!(
                "{extra}\n#[test] fn probe() {{ use std::io::Write; \
                 std::fs::OpenOptions::new().create(true).append(true)\
                 .open(\"{out}/{name}\").unwrap()\
                 .write_all(b\"r\\n\").unwrap(); \
                 if std::path::Path::new(\"{out}/red-{name}\").exists() \
                 {{ std::process::exit(101); }} }}\n"
            )
        };
        fs::write(root.join("td-js/src/lib.rs"), probe("js", "")).unwrap();
        let coupling = "pub const RUNS: &str = \"td-builder\";";
        fs::write(root.join("td-cpl/src/lib.rs"), probe("cpl", coupling)).unwrap();
        for name in ["td-js", "td-dep", "td-cpl"] {
            let deps = if name == "td-js" {
                "[dependencies]\ntd-dep = { path = \"../td-dep\" }"
            } else {
                ""
            };
            let manifest = format!(
                "[package]\nname='{name}'\nversion='0.1.0'\nedition='2021'\n[workspace]\n{deps}\n"
            );
            fs::write(root.join(format!("{name}/Cargo.toml")), manifest).unwrap();
            let lock = if name == "td-js" {
                "version = 4\n\n[[package]]\nname = \"td-dep\"\nversion = \"0.1.0\"\n\n\
                 [[package]]\nname = \"td-js\"\nversion = \"0.1.0\"\ndependencies = [\n \"td-dep\",\n]\n"
                    .to_string()
            } else {
                format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n")
            };
            fs::write(root.join(format!("{name}/Cargo.lock")), lock).unwrap();
        }
        assert!(git_ok(&root, &["add", "."]));
        let runner = root.join("target/release/td-builder");
        let set_runner = |revision: &str, fingerprint: char| {
            let fingerprint: String = std::iter::repeat_n(fingerprint, 64).collect();
            fs::write(
                &runner,
                format!("#!/bin/sh\n# {revision}\necho {fingerprint}\n"),
            )
            .unwrap();
            fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
        };
        let cmds = [
            "cargo test --frozen --manifest-path td-js/Cargo.toml".to_string(),
            "cargo test --frozen --manifest-path td-cpl/Cargo.toml".to_string(),
        ];
        let runs = |name: &str| {
            fs::read_to_string(tmp.join("out").join(name))
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };
        let run_with = |reuse: bool| {
            let code = run_cargo_groups_on(
                &allocation::Alloc::UNLIMITED,
                &root,
                &fixture_legs(&cmds),
                reuse.into(),
                Some(&shared),
                None,
                None,
            );
            (code, runs("js"), runs("cpl"))
        };
        let run = || {
            let (code, js, cpl) = run_with(true);
            assert_eq!(code, 0);
            (js, cpl)
        };
        set_runner("one", 'a');
        assert_eq!(run(), (1, 1));
        assert_eq!(
            run(),
            (1, 1),
            "both reused on the same content and builders"
        );
        set_runner("two", 'a');
        assert_eq!(run(), (1, 2), "the same engine keeps the uncoupled leg");
        fs::write(root.join("builder/src/x.rs"), "// edited\n").unwrap();
        assert_eq!(run(), (1, 3), "a builder edit reaches only the coupled leg");
        set_runner("three", 'b');
        assert_eq!(run(), (2, 4), "another engine runs both");
        // A runner that cannot name its engine is keyed by its bytes.
        let set_mute_runner = |revision: &str| {
            fs::write(&runner, format!("#!/bin/sh\n# {revision}\nexit 1\n")).unwrap();
            fs::set_permissions(&runner, fs::Permissions::from_mode(0o755)).unwrap();
        };
        set_mute_runner("four");
        assert_eq!(run(), (3, 5), "an unnamed engine runs both");
        assert_eq!(run(), (3, 5), "the same bytes reuse both");
        set_mute_runner("five");
        assert_eq!(run(), (4, 6), "other bytes run both");
        // A forced red is journaled under the engine-keyed digest too, so
        // the next run cannot take the earlier pass.
        fs::write(tmp.join("out/red-js"), "").unwrap();
        let (code, js, _) = run_with(false);
        assert_ne!(code, 0);
        assert_eq!(js, 5);
        fs::remove_file(tmp.join("out/red-js")).unwrap();
        assert_eq!(run().0, 6, "the red outweighs the earlier pass");
        assert_eq!(run().0, 6);
        fs::write(root.join("td-dep/src/lib.rs"), "// edited\n").unwrap();
        assert_eq!(run().0, 7, "an edit the crate reads runs it");
        let legs = fixture_legs(&[
            cmds[0].clone(),
            "cargo test --frozen --workspace".into(),
            "td-builder gate-crates crypto-cargo test --manifest-path td-js/Cargo.toml".into(),
        ]);
        assert!(engine_keyed_line(&legs[0]));
        assert!(!engine_keyed_line(&legs[1]));
        assert!(!engine_keyed_line(&legs[2]));
    }

    /// A cargo command that passed on this content is not run again, across
    /// a message-only amend too; a forced run that reds leaves nothing to
    /// reuse; an edit runs everything.
    #[test]
    fn a_cargo_command_that_passed_on_this_content_is_reused() {
        let sh = Command::new("sh")
            .args(["-c", "true"])
            .stdin(std::process::Stdio::null())
            .status();
        if !sh.is_ok_and(|s| s.success()) || Command::new("git").arg("--version").output().is_err()
        {
            eprintln!("SKIP: no sh or no git");
            return;
        }
        let _base_cleanup = crate::test_temp::TempDir::new("td-preflight-reuse").unwrap();
        let base = _base_cleanup.join("fixture");
        let _ = std::fs::remove_dir_all(&base);
        // The repo is the content; the counters live beside it, so running
        // a command does not itself change the key.
        let (repo, out) = (base.join("repo"), base.join("out"));
        let shared = base.join("verdicts");
        std::fs::create_dir_all(&repo).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let git = |args: &[&str]| {
            let ok = Command::new("git")
                .args(args)
                .current_dir(&repo)
                .env_remove("GIT_DIR")
                .env_remove("GIT_WORK_TREE")
                .env_remove("GIT_INDEX_FILE")
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_AUTHOR_NAME", "t")
                .env("GIT_AUTHOR_EMAIL", "t@example.invalid")
                .env("GIT_COMMITTER_NAME", "t")
                .env("GIT_COMMITTER_EMAIL", "t@example.invalid")
                .output()
                .is_ok_and(|o| o.status.success());
            assert!(ok, "git {args:?}");
        };
        git(&["init", "-q"]);
        std::fs::write(repo.join(".gitignore"), ".td-build-cache/\n").unwrap();
        std::fs::write(repo.join("code.rs"), "fn main() {}\n").unwrap();
        git(&["add", "."]);
        git(&["commit", "-qm", "seed"]);
        if preflight_host(&repo).is_none() {
            eprintln!("SKIP: the host toolchain cannot be asked (no rustfmt or clippy?)");
            return;
        }
        let o = out.display();
        let cmds = vec![
            format!("echo run >> {o}/one"),
            format!("echo run >> {o}/two; test ! -e {o}/broken"),
        ];
        let runs = |f: &str| {
            std::fs::read_to_string(out.join(f))
                .map(|t| t.lines().count())
                .unwrap_or(0)
        };
        let counts = || (runs("one"), runs("two"));
        assert_eq!(run_cargo_groups_with(&repo, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), (1, 1));
        assert_eq!(run_cargo_groups_with(&repo, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), (1, 1), "both reused on the same content");
        git(&["commit", "--amend", "-qm", "a new message"]);
        assert_eq!(run_cargo_groups_with(&repo, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), (1, 1), "a message-only amend keeps the key");
        // A forced run that reds leaves no pass for the next one to reuse.
        std::fs::write(out.join("broken"), "").unwrap();
        assert_ne!(run_cargo_groups_with(&repo, &cmds, false, Some(&shared)), 0);
        assert_eq!(counts(), (2, 2));
        assert_ne!(run_cargo_groups_with(&repo, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), (2, 3), "the red one reruns, the other is reused");
        // An edit is new content: everything runs.
        std::fs::remove_file(out.join("broken")).unwrap();
        std::fs::write(repo.join("code.rs"), "fn main() { () }\n").unwrap();
        assert_eq!(run_cargo_groups_with(&repo, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), (3, 4));
        // A command that edits the content as it runs proves nothing about
        // the content the run started on: its pass is not recorded, so with
        // the content put back it runs again while the other is reused.
        let r = repo.display();
        let editing = vec![
            format!("echo run >> {o}/one"),
            format!("echo run >> {o}/three; echo '// edited' >> {r}/code.rs"),
        ];
        assert_eq!(
            run_cargo_groups_with(&repo, &editing, true, Some(&shared)),
            0
        );
        std::fs::write(repo.join("code.rs"), "fn main() { () }\n").unwrap();
        assert_eq!(
            run_cargo_groups_with(&repo, &editing, true, Some(&shared)),
            0
        );
        assert_eq!((runs("one"), runs("three")), (3, 2));
        // Another worktree of the repository, at another path, with the same
        // content reuses what this one passed: the journal is the host's.
        git(&["add", "."]);
        git(&["commit", "-qm", "edit"]);
        assert_eq!(run_cargo_groups_with(&repo, &cmds, true, Some(&shared)), 0);
        let before = counts();
        let other = base.join("other");
        git(&["worktree", "add", "-q", "--detach", other.to_str().unwrap()]);
        assert_eq!(run_cargo_groups_with(&other, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), before, "the other worktree reuses both");
        // Commands no selection knows, as these stand-ins, carry only on the
        // identical tree: an edit there runs them again.
        std::fs::write(other.join("code.rs"), "fn main() { (); }\n").unwrap();
        assert_eq!(run_cargo_groups_with(&other, &cmds, true, Some(&shared)), 0);
        assert_eq!(counts(), (before.0 + 1, before.1 + 1));

        // Only a crate the tree holds has a view to pass in.
        std::fs::create_dir_all(repo.join("td-db-server/src")).unwrap();
        std::fs::write(
            repo.join("td-db-server/Cargo.toml"),
            "[package]\nname = \"td-db-server\"\nversion = \"0.1.0\"\n[workspace]\n",
        )
        .unwrap();
        std::fs::write(repo.join("td-db-server/src/lib.rs"), "").unwrap();
        let db = ["cargo test -h --manifest-path td-db-server/Cargo.toml >/dev/null".into()];
        assert_eq!(run_cargo_groups_with(&repo, &db, true, Some(&shared)), 0);
        let lock = shared.join(".td-db-server.lock");
        std::fs::remove_file(&lock).unwrap();
        assert_eq!(run_cargo_groups_with(&repo, &db, true, Some(&shared)), 0);
        assert!(!lock.exists(), "reused tests take no slot");
        let times = crate::check_timing::db_times();
        assert!(times.wait.is_zero() && times.run.is_zero());
    }

    /// Which recorded passes vouch for a tree: one on the tree itself, any
    /// command; one on another tree, only the commands cleared for it, the
    /// nearest trees weighed first; a tree that cannot be compared, none;
    /// and a red on this tree outweighs every pass, here or anywhere.
    #[test]
    fn a_shared_pass_vouches_only_where_its_tree_differs_in_nothing_the_command_reads() {
        use std::collections::HashSet;
        let t = |n: usize| format!("{n:040x}");
        let (now, t1, t2, old, broken) = (t(0), t(1), t(2), t(3), t(5));
        let line = |tree: &str, verdict: &str, cmd: &str| preflight_line(tree, verdict, cmd);
        let lines = vec![
            line(&old, PREFLIGHT_PASS, "ws"),
            line(&t1, PREFLIGHT_PASS, "ws"),
            line(&t1, PREFLIGHT_PASS, "jail"),
            line(&t2, PREFLIGHT_PASS, "ws"),
            line(&t2, PREFLIGHT_PASS, "jail"),
            line(&broken, PREFLIGHT_PASS, "ws"),
            line(&now, PREFLIGHT_PASS, "fmt"),
            line(&t1, PREFLIGHT_PASS, "other-command"),
            // Not lines: no verdict, an unknown one, a tree git would read
            // as an option.
            format!("{}\tws", t(6)),
            line(&t(7), "maybe", "ws"),
            line("--output=x", PREFLIGHT_PASS, "ws"),
        ];
        let wanted = ["ws", "jail", "fmt"].map(String::from);
        let distance = |from: &str| match from {
            f if f == t1 => Some(3),
            f if f == t2 => Some(1),
            f if f == old => Some(2),
            _ => None,
        };
        let cleared_for = |from: &str| -> Option<HashSet<String>> {
            match from {
                // The change from t1 selects ws, not jail.
                f if f == t1 => Some(["jail", "fmt"].map(String::from).into()),
                // From t2 it selects everything.
                f if f == t2 => Some(HashSet::new()),
                f if f == old => Some(["ws"].map(String::from).into()),
                _ => None,
            }
        };
        let (mut measured, mut asked) = (Vec::new(), Vec::new());
        let vouchers = shared_preflight_passes(
            &lines,
            &now,
            &wanted,
            &mut Default::default(),
            |from| {
                measured.push(from.to_string());
                distance(from)
            },
            |from| {
                asked.push(from.to_string());
                cleared_for(from)
            },
        );
        assert_eq!(vouchers.get("fmt"), Some(&vec![now.clone()]));
        assert_eq!(vouchers.get("jail"), Some(&vec![t1.clone()]));
        assert_eq!(vouchers.get("ws"), Some(&vec![old.clone()]));
        assert!(!vouchers.contains_key("other-command"));
        // Measured newest first, the identical tree never; weighed nearest
        // first, and one that cannot be compared not at all.
        assert_eq!(
            measured,
            [broken.clone(), t2.clone(), t1.clone(), old.clone()]
        );
        assert_eq!(asked, [t2.clone(), old.clone(), t1.clone()]);

        // A red here outweighs a pass here and every other tree's, until it
        // passes here again; a red after a concurrent pass still does.
        let carried =
            |_: &str| -> Option<HashSet<String>> { Some(["ws"].map(String::from).into()) };
        let near = |_: &str| Some(1);
        let ws = |lines: &[String]| {
            shared_preflight_passes(lines, &now, &wanted, &mut Default::default(), near, carried)
                .remove("ws")
                .unwrap_or_default()
        };
        let mut history = vec![
            line(&t1, PREFLIGHT_PASS, "ws"),
            line(&now, PREFLIGHT_PASS, "ws"),
            line(&now, PREFLIGHT_FAIL, "ws"),
        ];
        assert!(ws(&history).is_empty(), "a red here: no voucher");
        history.push(line(&now, PREFLIGHT_PASS, "ws"));
        assert_eq!(ws(&history), [now.clone(), t1.clone()]);
        history.push(line(&now, PREFLIGHT_FAIL, "ws"));
        assert!(ws(&history).is_empty(), "a red after a concurrent pass");
        // Another tree's own red withdraws its pass.
        let withdrawn = [
            line(&t1, PREFLIGHT_PASS, "ws"),
            line(&t1, PREFLIGHT_FAIL, "ws"),
        ];
        assert!(ws(&withdrawn).is_empty());
        // A red here withdraws the passes that vouched here, so an edit
        // that does not select the command cannot reach them again.
        let red = red_lines(Some(&now), &[t1.clone()], "ws");
        assert_eq!(
            red,
            [
                line(&now, PREFLIGHT_FAIL, "ws"),
                line(&t1, PREFLIGHT_FAIL, "ws")
            ]
        );
        let mut after = vec![line(&t1, PREFLIGHT_PASS, "ws")];
        after.extend(red);
        let edited = shared_preflight_passes(
            &after,
            &t(9),
            &wanted,
            &mut Default::default(),
            near,
            carried,
        );
        assert!(!edited.contains_key("ws"), "{edited:?}");
        assert!(red_lines(None, &[t1.clone()], "ws").is_empty());

        // Only the newest candidates are measured, and of those only the
        // nearest weighed, nearest first.
        let count = SHARED_PREFLIGHT_CANDIDATES + 2;
        let many: Vec<String> = (1..=count)
            .map(|n| line(&t(n), PREFLIGHT_PASS, "ws"))
            .collect();
        let (mut measured, mut weighed) = (0, Vec::new());
        let vouchers = shared_preflight_passes(
            &many,
            &now,
            &wanted,
            &mut Default::default(),
            |from| {
                measured += 1;
                (1..=count).find(|n| t(*n) == from)
            },
            |from| {
                weighed.push(from.to_string());
                Some(["ws"].map(String::from).into())
            },
        );
        assert_eq!(measured, SHARED_PREFLIGHT_CANDIDATES);
        let nearest: Vec<String> = (count - SHARED_PREFLIGHT_CANDIDATES + 1..)
            .take(SHARED_PREFLIGHT_TREES)
            .map(t)
            .collect();
        assert_eq!(weighed, nearest);
        assert_eq!(vouchers.get("ws"), Some(&nearest));
    }

    #[test]
    fn preflight_misses_describe_the_latest_usable_evidence() {
        use crate::check_timing::Misses;
        let now = "a".repeat(40);
        let prior = "b".repeat(40);
        let distant = "c".repeat(40);
        let wanted = [
            "blocked", "missing", "missing", "unmapped", "changed", "reused",
        ]
        .map(String::from);
        let lines = [
            preflight_line(&prior, PREFLIGHT_PASS, "blocked"),
            preflight_line(&now, PREFLIGHT_FAIL, "blocked"),
            preflight_line(&distant, PREFLIGHT_PASS, "unmapped"),
            preflight_line(&distant, PREFLIGHT_PASS, "missing"),
            preflight_line(&distant, PREFLIGHT_FAIL, "missing"),
            preflight_line(&distant, PREFLIGHT_PASS, "changed"),
            preflight_line(&prior, PREFLIGHT_PASS, "changed"),
            preflight_line(&now, PREFLIGHT_PASS, "reused"),
        ];
        let mut misses = Misses::default();
        let vouchers = shared_preflight_passes(
            &lines,
            &now,
            &wanted,
            &mut misses,
            |from| (from == prior).then_some(1),
            |_| Some(["blocked".to_string()].into()),
        );
        assert_eq!(vouchers.len(), 1);
        assert!(vouchers.contains_key("reused"));
        assert_eq!(
            misses,
            Misses {
                blocked: 1,
                no_pass: 2,
                not_compared: 1,
                affected: 1,
                ..Misses::default()
            }
        );
        let mut cold = Misses::default();
        assert!(
            shared_preflight_passes(&[], &now, &wanted, &mut cold, |_| None, |_| None).is_empty()
        );
        assert_eq!(cold.empty, wanted.len());
    }

    /// Compare real trees, including documents read by tests.
    #[test]
    fn a_tree_delta_keeps_the_readers_of_a_changed_document() {
        let root = repo_root();
        let Some(base) = preflight_git(&root, &["rev-parse", "HEAD^{tree}"], None)
            .and_then(|out| String::from_utf8(out).ok())
            .map(|tree| tree.trim_end().to_string())
            .filter(|tree| git_object_name(tree))
        else {
            eprintln!("SKIP: no git checkout");
            return;
        };
        let scratch = crate::test_temp::TempDir::new("td-preflight-delta").unwrap();
        let index = scratch.join("index");
        // `base` with `path` holding new bytes, written through a private
        // index into the repository's objects, as `content_tree` writes.
        let with = |path: &str, bytes: &[u8]| -> String {
            let blob_file = scratch.join("blob");
            std::fs::write(&blob_file, bytes).unwrap();
            let blob = preflight_git(
                &root,
                &["hash-object", "-w", "--", blob_file.to_str().unwrap()],
                None,
            )
            .unwrap();
            let blob = String::from_utf8(blob).unwrap();
            preflight_git(&root, &["read-tree", &base], Some(&index)).unwrap();
            let entry = format!("100644,{},{path}", blob.trim_end());
            preflight_git(
                &root,
                &["update-index", "--add", "--cacheinfo", &entry],
                Some(&index),
            )
            .unwrap();
            let tree = preflight_git(&root, &["write-tree"], Some(&index)).unwrap();
            String::from_utf8(tree).unwrap().trim_end().to_string()
        };
        let doc = with("td-login/THREAT-MODEL.md", b"a changed threat model\n");
        let threat = vec!["td-login/THREAT-MODEL.md".to_string()];
        assert_eq!(tree_delta(&root, &base, &doc).as_ref(), Some(&threat));
        assert_eq!(tree_delta(&root, &doc, &base).as_ref(), Some(&threat));

        let probe = "td-login/src/td_preflight_probe.rs";
        let code = with(probe, b"// probe\n");
        assert_eq!(
            tree_delta(&root, &base, &code),
            Some(vec![probe.to_string()])
        );
        let canon = canonical_preflight();
        let mut memo = ReaderGraphMemo::default();
        let cleared = cleared_preflights(
            &allocation::Alloc::UNLIMITED,
            Some(&mut memo),
            &root,
            &[probe.to_string()],
            &canon,
        )
        .unwrap();
        let known: std::collections::HashSet<String> = cargo_test_cmds_all(&root)
            .unwrap()
            .iter()
            .map(|c| canon(c))
            .collect();
        assert!(cleared.is_subset(&known));
        assert!(cleared
            .iter()
            .all(|c| cmd_manifest_crate(c) != Some("td-login")));
        assert!(cleared
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-png")));
        assert!(
            !cleared.iter().any(|c| is_format_check(c)),
            "the format check reads every source"
        );
        let me = std::env::current_exe()
            .ok()
            .and_then(|exe| shell_quote(&exe))
            .unwrap();
        assert!(known.iter().all(|c| !c.contains(&me)), "{me} in a command");

        let design = with("td-firstboot/DESIGN.md", b"changed design\n");
        for from in [&base, &code] {
            let paths = tree_delta(&root, from, &design).unwrap();
            assert_eq!(tree_delta(&root, &design, from).as_ref(), Some(&paths));
            let reused = cleared_preflights(
                &allocation::Alloc::UNLIMITED,
                Some(&mut memo),
                &root,
                &paths,
                &canon,
            )
            .unwrap();
            // Even a reader of just the hostname parser stays due.
            for command in &reused {
                let name = cmd_manifest_crate(command).expect("workspace checks must run");
                assert!(!matches!(name, "td-firstboot" | "td-compositor" | "td-web"));
                if from == &code {
                    assert_ne!(name, "td-login");
                }
            }
            assert!(reused
                .iter()
                .any(|c| cmd_manifest_crate(c) == Some("td-db-server")));
        }
        assert_eq!(tree_delta(&root, &design, &doc).unwrap().len(), 2);
        // Source-only workspace exemptions cannot clear a design change.
        for owner in ["td-forge", "td-mta"] {
            let design = with(&format!("{owner}/DESIGN.md"), b"change\n");
            let paths = tree_delta(&root, &base, &design).unwrap();
            let reused = cleared_preflights(
                &allocation::Alloc::UNLIMITED,
                Some(&mut memo),
                &root,
                &paths,
                &canon,
            )
            .unwrap();
            assert!(
                reused
                    .iter()
                    .all(|c| cmd_manifest_crate(c).is_some_and(|name| name != owner)),
                "{owner}"
            );
            assert!(
                reused
                    .iter()
                    .any(|c| cmd_manifest_crate(c) == Some("td-png")),
                "{owner}"
            );
        }
        // A document of a crate is the crate's; any other owes the workspace,
        // the format check and the crates that name it.
        for (path, due) in [
            ("td-login/THREAT-MODEL.md", "td-login"),
            ("td-firstboot/src/DESIGN.md", "td-firstboot"),
            ("AGENTS.md", "td-agent"),
            ("td-missing/DESIGN.md", "td-photo"),
        ] {
            let paths = tree_delta(&root, &base, &with(path, b"other\n")).unwrap();
            assert_eq!(paths, [path]);
            let reused = cleared_preflights(
                &allocation::Alloc::UNLIMITED,
                Some(&mut memo),
                &root,
                &paths,
                &canon,
            )
            .unwrap();
            assert!(
                reused
                    .iter()
                    .all(|c| cmd_manifest_crate(c).is_some_and(|name| name != due)),
                "{path}"
            );
            let free = reused
                .iter()
                .any(|c| cmd_manifest_crate(c) == Some("td-db-server"));
            assert!(free || path == "td-missing/DESIGN.md", "{path}");
        }
        // With a source beside it, both are owed.
        let both = ["AGENTS.md".to_string(), probe.to_string()];
        let reused =
            cleared_preflights(&allocation::Alloc::UNLIMITED, None, &root, &both, &canon).unwrap();
        for due in ["td-login", "td-agent"] {
            assert!(
                reused
                    .iter()
                    .all(|c| cmd_manifest_crate(c).is_some_and(|name| name != due)),
                "{due}"
            );
        }
        assert!(reused
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-png")));

        // A path the rule does not recognise owes everything.
        let stray = with("td-preflight-probe.txt", b"stray\n");
        let stray = tree_delta(&root, &base, &stray).and_then(|changed| {
            cleared_preflights(&allocation::Alloc::UNLIMITED, None, &root, &changed, &canon)
        });
        assert!(stray.is_none_or(|cleared| cleared.is_empty()));
        assert_eq!(tree_delta(&root, "--output=x", &base), None);
    }

    #[test]
    fn a_document_s_readers_name_it_or_make_up_names() {
        for text in [
            r#"include_str!("../../TESTING.md")"#,
            r#"format!("{name}.md")"#,
            r#"path.ends_with(".md")"#,
            r#"glob("*.md")"#,
            r#"path.extension() == Some("md".as_ref())"#,
            "include = ['TESTING.md']",
        ] {
            assert!(may_read_document(text, "TESTING.md"), "{text}");
        }
        let calls = |text: &str, document: &str| {
            concat_may_read(&allocation::Alloc::UNLIMITED, text, document).unwrap()
        };
        for text in [
            r#"let q = '"'; concat!("TEST", "ING.md");"#,
            r#"concat!(env!("CARGO_MANIFEST_DIR"), "/../TEST", "ING.md")"#,
            r#"concat!["x/TESTING.m", "d"]"#,
            r#"concat!(env!("STEM"), ".m", "d")"#,
            r#"concat!("m", "d")"#,
            r#"concat!("\\", "TEST", "ING.md")"#,
            r##"concat!(r#"a"b"#, "TEST", "ING.md")"##,
            r#"concat!(r"a\", "TEST", "ING.md")"#,
            r#"concat!("a;b", ';', "TEST", "ING.md")"#,
            r#"concat!("TEST", 'I', "NG.md")"#,
            r#"concat!("open", "#,
        ] {
            assert!(calls(text, "TESTING.md"), "{text}");
        }
        for text in [
            r#"Path::new(concat!("appli", "cations")).join("sub");"#,
            r#"&[concat!("appli", "cations"), "other"]"#,
            r#"concat!(env!("ROOT"), "appli", "cations/x")"#,
        ] {
            assert!(calls(text, "applications/a.md"), "{text}");
            assert!(!calls(text, "TESTING.md"), "{text}");
        }
        for text in [r#"include_str!("../DESIGN.md")"#, "let cmd = 1;"] {
            assert!(!may_read_document(text, "TESTING.md"), "{text}");
        }
        for text in [
            r#"read_dir("../net")"#,
            r#"root.join("net/src")"#,
            "dir = 'net'",
        ] {
            assert!(may_read_document(text, "net/RELEASES.md"), "{text}");
            assert!(!may_read_document(text, "TESTING.md"), "{text}");
        }
        assert!(!may_read_document(
            r#"join("td-net/src")"#,
            "net/RELEASES.md"
        ));
        let roster = discover_gate_crates(&repo_root()).unwrap();
        assert!(outside_document(&roster, "TESTING.md"));
        assert!(outside_document(&roster, "applications/updates.md"));
        assert!(!outside_document(&roster, "td-forge/DESIGN.md"));
        assert!(!outside_document(&roster, "td-forge/../TESTING.md"));
        assert!(!outside_document(&roster, "td-forge.rs"));
    }

    /// The readers of an outside document, scanned and through their own
    /// readers, whatever else the narrowing knows of the path.
    #[test]
    fn an_outside_document_owes_its_readers_and_theirs() {
        let scratch = crate::test_temp::TempDir::new("td-document-readers").unwrap();
        let root = scratch.join("tree");
        for (path, text) in [
            ("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n"),
            (
                "td-aa/src/lib.rs",
                "pub fn a() -> bool { std::fs::read(\"../NOTES.md\").is_ok() }\n",
            ),
            ("td-aa/src/other.rs", "\n"),
            ("td-bb/Cargo.toml", "[package]\nname = \"td-bb\"\n"),
            (
                "td-bb/src/lib.rs",
                "#[path = \"../../td-aa/src/lib.rs\"]\nmod a;\n",
            ),
            // A comment names it; no code does.
            (
                "td-cc/Cargo.toml",
                "[package]\nname = \"td-cc\" # NOTES.md\n",
            ),
            ("td-cc/src/lib.rs", "// NOTES.md\n"),
            // An embed no scan can follow.
            ("td-dd/Cargo.toml", "[package]\nname = \"td-dd\"\n"),
            ("td-dd/src/lib.rs", "include!(env!(\"FILE\"));\n"),
            (
                "td-ee/Cargo.toml",
                "[package]\nname = \"td-ee\"\ninclude = ['NOTES.md']\n",
            ),
            ("td-ee/src/lib.rs", "\n"),
        ] {
            let path = root.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let roster: Vec<GateCrate> = ["td-aa", "td-bb", "td-cc", "td-dd", "td-ee"]
            .iter()
            .map(|name| GateCrate {
                name: name.to_string(),
                ..GateCrate::default()
            })
            .collect();
        let readers = vec![("td-aa".to_string(), vec!["td-bb".to_string()])];
        for document in ["NOTES.md", "builder/src/NOTES.md"] {
            let found =
                document_readers(&allocation::Alloc::UNLIMITED, &root, &roster, document).unwrap();
            assert_eq!(found, ["td-aa", "td-dd", "td-ee"], "{document}");
            for changed in [
                vec![document.to_string()],
                vec![document.to_string(), "td-aa/src/other.rs".to_string()],
            ] {
                let mut selected = vec!["td-aa".to_string()];
                close_over_changed_readers(
                    &root,
                    &roster,
                    &mut selected,
                    &readers,
                    &mut Consumers::new(),
                    &changed,
                )
                .unwrap();
                assert_eq!(selected, ["td-aa", "td-bb"], "{changed:?}");
            }
        }
    }

    /// The host key's td-builder digest reads what the loader maps: a byte
    /// past the segments (the section headers, beside the symbol table)
    /// does not change it, the entry point does, and a file that is not an
    /// ELF is hashed whole.
    #[test]
    fn a_builder_digest_reads_what_runs_and_not_its_symbol_names() {
        // One copy of this test binary, a debug build of 100 MiB and more,
        // each case flipping a byte in it and back: every test of the crate
        // shares the run-capped process's data limit.
        let mut me = std::fs::read(std::env::current_exe().unwrap()).unwrap();
        let dir = crate::test_temp::TempDir::new("td-loaded-digest").unwrap();
        let digest = |name: &str, bytes: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, bytes).unwrap();
            let digest = loaded_digest(&path).unwrap();
            std::fs::remove_file(&path).unwrap();
            digest
        };
        let flipped = |me: &mut Vec<u8>, name: &str, at: usize, mask: u8| {
            me[at] ^= mask;
            let changed = digest(name, me);
            me[at] ^= mask;
            changed
        };
        let base = digest("base", &me);
        let last = me.len() - 1;
        assert_eq!(
            flipped(&mut me, "tail", last, 0xff),
            base,
            "nothing loaded changed"
        );
        // Where the section table starts, which moves with the symbol names.
        assert_eq!(flipped(&mut me, "shoff", 0x28, 0x08), base);
        assert_ne!(flipped(&mut me, "entry", 0x18, 0x01), base);
        // A byte in the middle of the executable segment: code.
        let field = |at: usize, n: usize| {
            let mut wide = [0u8; 8];
            wide[..n].copy_from_slice(&me[at..at + n]);
            u64::from_le_bytes(wide) as usize
        };
        let (phoff, entsize, count) = (field(0x20, 8), field(0x36, 2), field(0x38, 2));
        let code = (0..count)
            .map(|n| phoff + n * entsize)
            .find(|at| field(*at, 4) == 1 && field(at + 4, 4) & 1 == 1)
            .map(|at| field(at + 8, 8) + field(at + 32, 8) / 2)
            .expect("an executable PT_LOAD");
        assert!(code > 0x1000, "away from the headers");
        // What the streamed digest covers, recomputed from slices of the one
        // copy: the header with its section-table fields zeroed, the program
        // headers, then each PT_LOAD's bytes, the zeroed header where one
        // covers it. Its segments span many of the stream's buffers.
        let mut header = me[..0x40].to_vec();
        header[0x28..0x30].fill(0);
        header[0x3a..0x40].fill(0);
        let mut h = crate::sha256::Sha256::new();
        h.update(b"elf-load");
        h.update(&header);
        h.update(&me[phoff..phoff + entsize * count]);
        for at in (0..count).map(|n| phoff + n * entsize) {
            if field(at, 4) != 1 {
                continue;
            }
            let start = field(at + 8, 8);
            let end = start + field(at + 32, 8);
            if start < 0x40 {
                h.update(&header[start..end.min(0x40)]);
            }
            if end > 0x40 {
                h.update(&me[start.max(0x40)..end]);
            }
        }
        assert_eq!(h.finalize().to_vec(), base);
        assert_ne!(flipped(&mut me, "code", code, 0x01), base);
        // Not a regular file: no digest, rather than an empty one.
        assert_eq!(loaded_digest(&dir), None);
        // A header these fields cannot follow is hashed whole, not as absent.
        let (mut cut, mut other_cut) = (me[..0x30].to_vec(), me[..0x30].to_vec());
        other_cut[0x2f] ^= 0x01;
        assert_ne!(digest("cut", &cut), digest("other-cut", &other_cut));
        cut[0x28] ^= 0x01;
        assert_ne!(digest("cut-shoff", &cut), digest("other-cut", &other_cut));
        let text = b"not an elf".to_vec();
        let mut other = text.clone();
        other[0] = b'N';
        assert_ne!(digest("text", &text), digest("other", &other));
    }

    #[test]
    fn preflight_profiles_cover_defaults_and_overrides() {
        // The workspace preflight itself inherits both defaults.
        for debug in [None, Some("2")] {
            for incremental in [None, Some("true")] {
                let mut test = Command::new(std::env::current_exe().unwrap());
                for (key, value) in [
                    ("CARGO_PROFILE_DEV_DEBUG", debug),
                    ("CARGO_PROFILE_DEV_INCREMENTAL", incremental),
                ] {
                    match value {
                        Some(v) => test.env(key, v),
                        None => test.env_remove(key),
                    };
                }
                let result = test
                    .arg("preflight_profiles_default_only_missing_dev_settings")
                    .output()
                    .unwrap();
                let log = String::from_utf8_lossy(&result.stdout);
                assert!(result.status.success() && log.contains("1 passed"), "{log}");
            }
        }
    }

    const ONE_JOB: crate::host_bin::BuildJobs<'static> = crate::host_bin::BuildJobs {
        count: "1",
        makeflags: None,
        libraries: None,
        hidden: None,
    };

    #[test]
    fn preflight_profiles_default_only_missing_dev_settings() {
        let root = repo_root();
        let net = net_test_cargo(&allocation::Alloc::UNLIMITED, &root, false).unwrap();
        for (key, default) in [
            ("CARGO_PROFILE_DEV_DEBUG", "line-tables-only"),
            ("CARGO_PROFILE_DEV_INCREMENTAL", "false"),
        ] {
            let inherited = std::env::var_os(key);
            let set = net.get_envs().find(|(name, _)| *name == key);
            if inherited.is_some() {
                assert!(set.is_none(), "{key} should be inherited");
            } else {
                assert_eq!(
                    set.and_then(|(_, v)| v),
                    Some(std::ffi::OsStr::new(default))
                );
            }
            let (code, out) = crate::host_bin::run_preflight_line(
                &allocation::Alloc::UNLIMITED,
                &root,
                &format!("printf %s \"${key}\""),
                ONE_JOB,
                false,
            );
            assert_eq!(code, 0);
            assert_eq!(
                out,
                inherited
                    .unwrap_or_else(|| default.into())
                    .as_encoded_bytes()
            );
        }
    }

    #[test]
    fn db_preflight_only_serializes_the_server_tests() {
        let cmds = super::cargo_test_cmds_all(&allocation::Alloc::UNLIMITED, &repo_root()).unwrap();
        let selected: Vec<_> = cmds
            .iter()
            .filter(|cmd| cmd.db_test())
            .map(|cmd| &cmd.line)
            .collect();
        assert_eq!(selected.len(), 1);
        assert!(
            selected[0].starts_with("cargo test --frozen --manifest-path td-db-server/Cargo.toml ")
        );
    }

    #[test]
    fn db_preflight_waits_before_timing_and_holds_through_execution() {
        use std::sync::{mpsc, Mutex};
        use std::time::Duration;
        let tmp = crate::test_temp::TempDir::new("db-preflight-lock").unwrap();
        let journal = crate::verdict_journal::Journal::new(tmp.to_path_buf());
        let first = journal.hold_db_tests(|| panic!("uncontended")).unwrap();
        let db = Mutex::new(crate::check_timing::DbTimes::default());
        let cmd = &fixture_legs(&["cargo test --manifest-path td-db-server/Cargo.toml".into()])[0];
        let path = tmp.join(".td-db-server.lock");
        let probe = std::fs::File::open(&path).unwrap();
        std::fs::write(&path, "probe\n").unwrap();
        journal.forget("probe");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "probe\n");
        std::thread::scope(|scope| {
            let (send, receive) = mpsc::channel();
            let worker = scope.spawn(move || {
                let _first = first;
                receive.recv_timeout(Duration::from_secs(10)).unwrap();
            });
            let ((), elapsed) = time_preflight(
                cmd,
                Some(&journal),
                &db,
                |message| {
                    if message.to_string().starts_with("waiting") {
                        send.send(()).unwrap();
                    }
                },
                || {
                    assert!(matches!(
                        probe.try_lock(),
                        Err(std::fs::TryLockError::WouldBlock)
                    ));
                },
            );
            worker.join().unwrap();
            let times = db.lock().unwrap();
            assert!(!times.wait.is_zero());
            assert_eq!(times.run, elapsed);
        });
        // A bad shared lock must not suppress execution or redirect to another file.
        std::fs::remove_file(&path).unwrap();
        std::os::unix::fs::symlink(tmp.join("redirect"), &path).unwrap();
        assert!(journal.hold_db_tests(|| panic!()).is_err());
        assert_eq!(
            time_preflight(cmd, Some(&journal), &db, |_| {}, || 17).0,
            17
        );
        assert!(!tmp.join("redirect").exists());
    }

    #[test]
    fn failed_db_preflight_releases_the_shared_slot() {
        let tmp = crate::test_temp::TempDir::new("db-preflight").unwrap();
        let shared = tmp.join("shared");
        let root = tmp.join("empty");
        std::fs::create_dir(&root).unwrap();
        let cmd = "cargo test --frozen --manifest-path td-db-server/Cargo.toml";
        // No manifest here. The failed attempt must still take the slot.
        assert_ne!(
            run_cargo_groups_with(&root, &[cmd.into()], false, Some(&shared)),
            0
        );
        let probe = std::fs::File::open(shared.join(".td-db-server.lock")).unwrap();
        assert!(crate::sandbox::retry_briefly(
            || probe.try_lock().is_ok(),
            |ok| *ok
        ));
    }

    /// The cargo groups: one per manifest in table order, run to their end,
    /// with the first non-zero exit in table order as the verdict, and no
    /// group's output torn by another's. Real children, since the capture and
    /// the concurrency are what can break.
    #[test]
    fn cargo_groups_run_every_group_and_report_the_first_failure_in_order() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-cargo-groups").unwrap();
        let root = _root_cleanup.join("fixture");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        // Removed however the assertions below end.
        // Shell stand-ins for the cargo lines: the runner keys groups by the
        // `--manifest-path <crate>/Cargo.toml` spelling and runs the text. The
        // one on stderr proves the streams are joined in order.
        let cmds = vec![
            "echo ws-test; test -n \"$CARGO_BUILD_JOBS\"".to_string(),
            // The sleep lands b's failure before a's in time, so the verdict
            // below proves table order beats completion order.
            "echo a-test --manifest-path a/Cargo.toml; sleep 0.2; exit 3".to_string(),
            "echo b-test --manifest-path b/Cargo.toml".to_string(),
            "echo ws-clippy".to_string(),
            "echo a-clippy --manifest-path a/Cargo.toml; touch a-clippy-ran".to_string(),
            "echo b-clippy --manifest-path b/Cargo.toml; touch b-clippy-ran; exit 5".to_string(),
        ];
        let code = run_cargo_groups_with(&root, &cmds, false, None);
        // a's failure comes first in table order, so it is the verdict even
        // though b failed too...
        assert_eq!(code, 3);
        // ...b still ran to its end, and a stopped at its first failure.
        assert!(
            root.join("b-clippy-ran").is_file(),
            "every group runs to its end"
        );
        assert!(
            !root.join("a-clippy-ran").is_file(),
            "a group stops at its first failure"
        );
        assert_eq!(
            run_cargo_groups_with(&root, &["true".to_string()], true, None),
            0
        );
        assert_eq!(run_cargo_groups_with(&root, &[], true, None), 0);
        let (got, out) = crate::host_bin::run_preflight_line(
            &allocation::Alloc::UNLIMITED,
            &root,
            "echo one; echo two >&2; echo three",
            ONE_JOB,
            false,
        );
        assert_eq!(got, 0);
        assert_eq!(String::from_utf8_lossy(&out), "one\ntwo\nthree\n");
        assert_eq!(cargo_group_plan(20, 16, None), (4, 4));
        assert_eq!(cargo_group_plan(2, 16, None), (2, 8));
        assert_eq!(cargo_group_plan(20, 2, None), (1, 2));
        assert_eq!(cargo_group_plan(20, 0, None), (1, 1));
        assert_eq!(cargo_group_plan(0, 16, None), (0, 0));
        // A caller's count is the run's, not each cargo's: the host's memory
        // budget is what sets it.
        assert_eq!(cargo_group_plan(20, 16, Some(2)), (2, 1));
        assert_eq!(cargo_group_plan(20, 16, Some(7)), (4, 1));
        assert_eq!(cargo_group_plan(20, 16, Some(12)), (4, 3));
        assert_eq!(cargo_group_plan(20, 16, Some(1)), (1, 1));
        assert_eq!(cargo_group_plan(1, 16, Some(2)), (1, 2));
        assert_eq!(cargo_group_plan(20, 16, Some(0)), (4, 4));
        // Hosted: the base grant's jobs per lane, at most the CPUs over the
        // lanes, each further lane borrowing a job's 2 GiB per job.
        assert_eq!(hosted_lanes(87, 16, 0, 4 << 30, false), (4, 2, 4));
        assert_eq!(hosted_lanes(87, 16, 0, 32 << 30, false), (4, 4, 8));
        assert_eq!(hosted_lanes(2, 16, 0, 4 << 30, false), (2, 2, 4));
        assert_eq!(hosted_lanes(87, 4, 0, 8 << 30, false), (1, 4, 8));
        assert_eq!(hosted_lanes(87, 16, 0, 1 << 30, false), (4, 1, 2));
        assert_eq!(hosted_lanes(1, 1, 0, 4 << 30, false), (1, 1, 2));
        // Beside check targets, the lanes keep their width and leave the
        // targets' jobs on the CPUs.
        assert_eq!(hosted_lanes(87, 16, 2, 4 << 30, false), (4, 2, 4));
        assert_eq!(hosted_lanes(87, 16, 2, 32 << 30, false), (4, 3, 6));
        assert_eq!(hosted_lanes(87, 4, 2, 8 << 30, false), (1, 2, 4));
        // A 16 GiB check guest's base pays for one job, so its lanes are
        // half its CPUs.
        assert_eq!(hosted_lanes(442, 8, 0, 2 << 30, false), (4, 1, 2));
        assert_eq!(hosted_lanes(3, 8, 0, 2 << 30, false), (3, 1, 2));
        assert_eq!(hosted_lanes(442, 8, 4, 2 << 30, false), (2, 1, 2));
        assert_eq!(hosted_lanes(442, 2, 0, 2 << 30, false), (1, 1, 2));
        // Alone in a guest, a base that pays for two jobs costs no lane.
        assert_eq!(hosted_lanes(442, 8, 0, 4 << 30, false), (2, 2, 4));
        assert_eq!(hosted_lanes(442, 8, 0, 4 << 30, true), (4, 2, 4));
        assert_eq!(hosted_lanes(442, 8, 0, 2 << 30, true), (4, 1, 2));
        assert_eq!(hosted_lanes(442, 16, 0, 4 << 30, true), (4, 2, 4));
        assert_eq!(hosted_lanes(442, 4, 0, 4 << 30, true), (2, 2, 4));
        assert_eq!(hosted_lanes(1, 8, 0, 4 << 30, true), (1, 2, 4));
        // Then a job for each CPU left, as far as the pool lends.
        let spare = |cpus, lanes, pool: usize| {
            let left = std::cell::Cell::new(pool);
            let (grants, jobs) = spare_jobs(cpus, lanes, || {
                left.set(left.get().checked_sub(1)?);
                Some(())
            });
            assert_eq!(grants.iter().flatten().count(), jobs);
            jobs
        };
        assert_eq!(spare(8, 4, 1), 1);
        assert_eq!(spare(8, 4, 9), 4);
        assert_eq!(spare(8, 8, 9), 0);
        assert_eq!(spare(4, 8, 9), 0);
        assert_eq!(spare(64, 8, 99), MAX_SPARE_JOBS);
        // The targets leave the lanes a gate's grant only when they end.
        let ended = std::sync::atomic::AtomicBool::new(false);
        let beside = Beside {
            ended: Some(&ended),
            ..Beside::default()
        };
        assert!(beside.running() && !Beside::default().running());
        ended.store(true, std::sync::atomic::Ordering::Release);
        assert!(!beside.running());
    }

    #[test]
    fn cargo_lanes_restore_room_for_a_waiting_request_between_groups() {
        use crate::check_memory::{HostBudget, TokenPool, TOKEN_BYTES};
        let dir = crate::test_temp::TempDir::new("td-cargo-lanes").unwrap();
        // Scale the pool to six tokens. One is the running request, two
        // are loans, and a peer has since acquired a two-token gate.
        let budget = HostBudget {
            work_bytes: 6 * TOKEN_BYTES,
            reserve_bytes: 0,
            token_count: 6,
            base_tokens: 1,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&dir, &budget).unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let _base = pool.acquire(1, 2, &late).unwrap();
        let loan = || pool.acquire(1, 3, &late).unwrap();
        let mut grants = [Some(loan()), Some(loan())];
        assert!(keep_cargo_lane(&mut grants, 1, || Some(loan())));
        let _gate = pool.acquire(2, 0, &late).unwrap();
        assert!(pool.acquire(1, 2, &|| true).is_err());
        assert!(!keep_cargo_lane(&mut grants, 1, || pool
            .acquire(1, 3, &|| true)
            .ok()));
        assert_eq!(grants.iter().flatten().count(), 1);
        assert!(pool.acquire(1, 2, &|| true).is_err());
        assert!(!keep_cargo_lane(&mut grants, 1, || pool
            .acquire(1, 3, &|| true)
            .ok()));
        let _peer = pool.acquire(1, 2, &late).unwrap();
        assert!(keep_cargo_lane(&mut grants, 1, || panic!(
            "base lane must keep running"
        )));
    }

    #[test]
    fn cargo_groups_drain_after_two_workers_return_loans() {
        use crate::check_memory::{HostBudget, TokenPool, GIB};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let dir = crate::test_temp::TempDir::new("td-cargo-drain").unwrap();
        // Model a four-token loan with a single lock in the fixture.
        let pool = TokenPool::create(
            &dir.join("tokens"),
            &HostBudget {
                work_bytes: 3 * GIB,
                reserve_bytes: 0,
                token_count: 3,
                base_tokens: 1,
                gate_tokens: 2,
            },
        )
        .unwrap();
        let calls = AtomicUsize::new(0);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let borrow = |tokens, _| {
            assert_eq!(tokens, 4);
            (calls.fetch_add(1, Ordering::Relaxed) < 3).then(|| {
                pool.acquire(1, 0, &|| std::time::Instant::now() > deadline)
                    .unwrap()
            })
        };
        let cmds: Vec<_> = (0..12)
            .map(|i| format!("touch ran-{i}; echo --manifest-path td-group-{i}/Cargo.toml"))
            .collect();
        let code = run_cargo_groups_on(
            &allocation::Alloc::UNLIMITED,
            &dir,
            &fixture_legs(&cmds),
            false.into(),
            None,
            None,
            Some(CargoHost {
                base: 4 * GIB,
                cpus: 16,
                beside: 0,
                shared: None,
                guest: None,
                borrow: &borrow,
            }),
        );
        assert_eq!(code, 0);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            5,
            "three loans and two refusals"
        );
        for i in 0..12 {
            assert!(dir.join(format!("ran-{i}")).exists());
        }
    }

    /// Three lanes of two jobs share the one each does not hold itself, on
    /// the base grant and two loans. A running command takes them, and one
    /// the targets leave behind. While it holds them its siblings run every
    /// other group without renewing a loan, and return both as soon as it
    /// gives them back, before it ends.
    #[test]
    fn cargo_lanes_share_their_jobs_and_gain_the_targets() {
        use crate::check_memory::{HostBudget, TokenPool, GIB};
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = crate::test_temp::TempDir::new("td-cargo-shared").unwrap();
        let budget = HostBudget {
            work_bytes: 3 * GIB,
            reserve_bytes: 0,
            token_count: 3,
            base_tokens: 1,
            gate_tokens: 2,
        };
        let pool = TokenPool::create(&dir.join("tokens"), &budget).unwrap();
        // Each wait has its own minute, which only a broken run uses up.
        let within = || {
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
            move || std::time::Instant::now() > deadline
        };
        let wait = |ready: &dyn Fn() -> bool| {
            let late = within();
            // Asked once more, a pool that was free can refuse: a process
            // started beside this test keeps its locks until its exec.
            while !ready() {
                if late() {
                    return false;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            true
        };
        // The last refusal, for the failure message.
        let refusal = std::sync::Mutex::new(String::new());
        let ask = |tokens, late: &dyn Fn() -> bool| {
            let permit = pool.acquire(tokens, 0, late);
            permit.map_err(|why| *refusal.lock().unwrap() = why).ok()
        };
        let loans = AtomicUsize::new(0);
        let borrow = |tokens, _| {
            assert_eq!(tokens, 4);
            loans.fetch_add(1, Ordering::Relaxed);
            ask(1, &within())
        };
        let shared = shared_jobs::SharedJobs::new(&allocation::Alloc::UNLIMITED).unwrap();
        let hold = "path=${CARGO_MAKEFLAGS##*fifo:}; test $CARGO_BUILD_JOBS = 2; \
                    head -c 3 \"$path\" > held; touch three; \
                    until [ -e more ]; do sleep 0.01; done; \
                    head -c 1 \"$path\" >> held; touch took; \
                    until [ -e give ]; do sleep 0.01; done; cat held > \"$path\"; \
                    until [ -e end ]; do sleep 0.01; done; : --manifest-path a/Cargo.toml";
        let mut cmds = vec![hold.to_string()];
        cmds.extend((0..4).map(|i| {
            format!("until [ -e took ]; do sleep 0.01; done; touch ran-{i}; : --manifest-path b{i}/Cargo.toml")
        }));
        let (three, fourth, took, ran, kept, returned, code) = std::thread::scope(|scope| {
            let run = scope.spawn(|| {
                run_cargo_groups_on(
                    &allocation::Alloc::UNLIMITED,
                    &dir,
                    &fixture_legs(&cmds),
                    false.into(),
                    None,
                    None,
                    Some(CargoHost {
                        base: 4 * GIB,
                        cpus: 14,
                        beside: 2,
                        shared: Some(&shared),
                        guest: None,
                        borrow: &borrow,
                    }),
                )
            });
            // With three jobs in the command's hands, none is left to share.
            let three = wait(&|| dir.join("three").exists());
            let fourth = shared.take(1);
            shared.add(1);
            std::fs::write(dir.join("more"), b"").unwrap();
            let took = wait(&|| dir.join("took").exists());
            if !took {
                // Let the commands end, so the test fails rather than hangs.
                shared.add(4);
                std::fs::write(dir.join("took"), b"").unwrap();
            }
            let ran = wait(&|| (0..4).all(|i| dir.join(format!("ran-{i}")).exists()));
            // Time for the other lanes to return a loan wrongly; too little
            // on a slow host passes.
            std::thread::sleep(LOAN_POLL * 2);
            let kept = pool.acquire(2, 0, &|| true).is_err();
            std::fs::write(dir.join("give"), b"").unwrap();
            let returned = wait(&|| ask(3, &|| true).is_some());
            std::fs::write(dir.join("end"), b"").unwrap();
            let code = run.join().unwrap();
            (three, fourth, took, ran, kept, returned, code)
        });
        let why = refusal.into_inner().unwrap();
        assert!(three, "the lanes did not share three jobs: {why:?}");
        assert!(!fourth, "the lanes shared a fourth job");
        assert!(took, "the command never had four jobs");
        assert!(ran, "the other lanes stopped");
        assert!(kept, "a loan was returned while its job was in use");
        assert_eq!(
            loans.load(Ordering::Relaxed),
            2,
            "loans asked for; last refusal: {why:?}"
        );
        assert!(returned, "a loan outlived its job: {why}");
        assert_eq!(code, 0);
        assert!(shared.take(2) && !shared.take(1), "two loans took one each");
    }

    /// Two lanes of one job: the one that runs out of groups leaves its job
    /// to the other's build, whether the run's own grant pays for both or,
    /// in a run nothing else can borrow beside, a loan it then keeps. Such
    /// a run also shares a job the pool can pay for beside the lanes' own.
    #[test]
    fn a_finished_cargo_lane_leaves_its_job_to_the_others() {
        use crate::check_memory::{HostBudget, TokenPool, GIB};
        let waits = "test $CARGO_BUILD_JOBS = 1; head -c 1 \"${CARGO_MAKEFLAGS##*fifo:}\" > held; \
                     touch took; : --manifest-path a/Cargo.toml";
        let ends = ": --manifest-path b/Cargo.toml";
        let stays = "until [ -e took ]; do sleep 0.01; done; : --manifest-path b/Cargo.toml";
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        for (alone, tokens, other) in [(false, 3, ends), (true, 3, ends), (true, 5, stays)] {
            let cmds = [waits.to_string(), other.to_string()];
            let dir = crate::test_temp::TempDir::new("td-cargo-last").unwrap();
            let budget = HostBudget {
                work_bytes: tokens as u64 * GIB,
                reserve_bytes: 0,
                token_count: tokens,
                base_tokens: 1,
                gate_tokens: 2,
            };
            let pool = TokenPool::create(&dir.join("tokens"), &budget).unwrap();
            // Refused by count, never by a wait for tokens.
            let left = std::sync::atomic::AtomicUsize::new(if alone { tokens } else { 0 });
            let borrow = |tokens, _| {
                use std::sync::atomic::Ordering::Relaxed;
                left.try_update(Relaxed, Relaxed, |left| left.checked_sub(tokens))
                    .ok()?;
                pool.acquire(tokens, 0, &late).ok()
            };
            let shared = shared_jobs::SharedJobs::new(&allocation::Alloc::UNLIMITED).unwrap();
            let (gained, code) = std::thread::scope(|scope| {
                let run = scope.spawn(|| {
                    run_cargo_groups_on(
                        &allocation::Alloc::UNLIMITED,
                        &dir,
                        &fixture_legs(&cmds),
                        false.into(),
                        None,
                        None,
                        Some(CargoHost {
                            base: if alone { 2 * GIB } else { 4 * GIB },
                            cpus: if alone { 4 } else { 8 },
                            beside: if alone { 0 } else { 2 },
                            shared: Some(&shared),
                            guest: alone.then_some(GUEST),
                            borrow: &borrow,
                        }),
                    )
                });
                while !run.is_finished() && !late() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let gained = run.is_finished();
                if !gained {
                    shared.add(1);
                }
                (gained, run.join().unwrap())
            });
            assert!(gained, "alone {alone}, {tokens} tokens: no job to share");
            assert_eq!(code, 0);
            let back = pool.acquire(tokens, 0, &late);
            assert!(back.is_ok(), "a loan outlived the run: {back:?}");
        }
    }

    /// A guest with memory for every lane.
    const GUEST: Guest<'_> = Guest {
        roomy: &|| true,
        loans: &|_| MAX_CARGO_GROUPS,
    };

    /// A lane that finds the last group started while it slept borrows
    /// nothing, and one whose loan the pool can never pay for asks for none.
    #[test]
    fn a_guests_lane_asks_for_no_loan_in_vain() {
        let grants = std::sync::Mutex::new([const { None::<()> }; MAX_CARGO_GROUPS]);
        let since = std::time::Instant::now();
        let done = || since.elapsed() >= LOAN_POLL;
        assert!(!join_cargo_lane(&grants, done, |_| Some(())));
        assert!(grants.lock().unwrap().iter().all(Option::is_none));

        let dir = crate::test_temp::TempDir::new("td-cargo-small").unwrap();
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let cmds: Vec<_> = (0..4)
            .map(|i| format!("sleep 0.3; : --manifest-path c{i}/Cargo.toml"))
            .collect();
        let code = run_cargo_groups_on(
            &allocation::Alloc::UNLIMITED,
            &dir,
            &fixture_legs(&cmds),
            false.into(),
            None,
            None,
            Some(CargoHost {
                base: 4 * crate::check_memory::GIB,
                cpus: 16,
                beside: 2,
                shared: None,
                guest: Some(Guest {
                    loans: &|_| 0,
                    ..GUEST
                }),
                borrow: &|_, _| {
                    asked.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    None
                },
            }),
        );
        assert_eq!((code, asked.into_inner()), (0, 0));
    }

    /// A guest's lane refused its loan at the start asks again, joins once
    /// the pool lends, brings its job and runs what is left; one never lent
    /// it ends with the groups and brings none. No loan is asked for again
    /// once held.
    #[test]
    fn a_refused_cargo_lane_in_a_guest_joins_when_it_is_lent_its_loan() {
        use crate::check_memory::{HostBudget, TokenPool, GIB};
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        for lends in [true, false] {
            let dir = crate::test_temp::TempDir::new("td-cargo-join").unwrap();
            let budget = HostBudget {
                work_bytes: 6 * GIB,
                reserve_bytes: 0,
                token_count: 6,
                base_tokens: 2,
                gate_tokens: 2,
            };
            let pool = TokenPool::create(&dir.join("tokens"), &budget).unwrap();
            let asked = AtomicUsize::new(0);
            let lent = AtomicBool::new(false);
            let borrow = |tokens, loans| {
                assert_eq!(loans, 0, "asked beside a held loan");
                let ask = asked.fetch_add(1, Ordering::Relaxed);
                if ask == 2 {
                    std::fs::write(dir.join("refused"), b"").unwrap();
                }
                if ask < 3 || !lends {
                    return None;
                }
                assert!(!lent.swap(true, Ordering::Relaxed), "asked again");
                pool.acquire(tokens, 0, &late).ok()
            };
            // The first lane is held until the other has run the rest, or
            // in vain asked for its loan.
            let until = if lends { "last" } else { "refused" };
            let cmds = [
                format!(
                    "until [ -e {until} ]; do sleep 0.01; done; : --manifest-path a/Cargo.toml"
                ),
                ": --manifest-path b/Cargo.toml".to_string(),
                "touch last; : --manifest-path c/Cargo.toml".to_string(),
            ];
            let shared = shared_jobs::SharedJobs::new(&allocation::Alloc::UNLIMITED).unwrap();
            let (joined, code) = std::thread::scope(|scope| {
                let run = scope.spawn(|| {
                    run_cargo_groups_on(
                        &allocation::Alloc::UNLIMITED,
                        &dir,
                        &fixture_legs(&cmds),
                        false.into(),
                        None,
                        None,
                        Some(CargoHost {
                            base: 4 * GIB,
                            cpus: 7,
                            beside: 2,
                            shared: Some(&shared),
                            guest: Some(GUEST),
                            borrow: &borrow,
                        }),
                    )
                });
                while !run.is_finished() && !late() {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                let ended = run.is_finished();
                if !ended {
                    // Let the first group end, so the test fails, not hangs.
                    std::fs::write(dir.join(until), b"").unwrap();
                }
                (ended, run.join().unwrap())
            });
            assert!(joined, "the refused lane never ran a group");
            assert_eq!(code, 0);
            assert!(dir.join("last").exists());
            // Two jobs a lane: the second of each and, ended, its own.
            let paid = if lends { 4 } else { 2 };
            assert!(shared.take(paid) && !shared.take(1), "{lends}");
            assert!(pool.acquire(6, 0, &late).is_ok(), "a loan outlived the run");
        }
    }

    /// A forge run's report has its lanes, with the least free memory, and
    /// where and when each command ran.
    #[test]
    fn a_guests_report_has_its_lanes_and_each_commands_place() {
        use crate::check_memory::{Lowest, GIB};
        crate::forge_manifest::in_both_modes(
            "affected::tests::a_guests_report_has_its_lanes_and_each_commands_place",
            |forge| {
                let dir = crate::test_temp::TempDir::new("td-cargo-report").unwrap();
                crate::forge_manifest::reset(&dir).unwrap();
                // The second lane is never lent its loan.
                let cmds: Vec<_> = (0..2)
                    .map(|i| format!("sleep 0.1; : --manifest-path c{i}/Cargo.toml"))
                    .collect();
                let code = run_cargo_groups_on(
                    &allocation::Alloc::UNLIMITED,
                    &dir,
                    &fixture_legs(&cmds),
                    false.into(),
                    None,
                    None,
                    Some(CargoHost {
                        base: 4 * GIB,
                        cpus: 7,
                        beside: 2,
                        shared: None,
                        guest: Some(GUEST),
                        borrow: &|_, _| None,
                    }),
                );
                assert_eq!(code, 0);
                let mut ran = GuestLanes {
                    first: 2,
                    lanes: 4,
                    jobs: 2,
                    spare: 0,
                    unlent: 7,
                    held_back: 9,
                    lowest: Some(Lowest {
                        bytes: 12 * GIB,
                        at: std::time::Duration::from_millis(34),
                    }),
                };
                let took = std::time::Duration::from_millis(56);
                report_guest_lanes(&dir, took, &ran);
                ran.unlent = u64::MAX;
                ran.held_back = u64::MAX;
                report_guest_lanes(&dir, took, &ran);
                let mut bytes = Vec::new();
                let all = allocation::Alloc::UNLIMITED;
                let entries = crate::forge_manifest::ENTRIES;
                crate::forge_manifest::read_run_file(&all, &dir, entries, &mut bytes).unwrap();
                let text = String::from_utf8(bytes).unwrap();
                if !forge {
                    assert_eq!(text, "");
                    return;
                }
                assert!(text.contains("\tlanes=1 first=1 jobs=2 "), "{text}");
                let reserve = mib(crate::check_memory::reserve_bytes().unwrap_or(0));
                let end = format!("reserve-mib={reserve}\tthis\n");
                let line = format!(
                    "phase\tcargo-lanes\t-\t-\t56\tlanes=4 first=2 jobs=2 spare=0 unlent=7 \
                     held-back=9 low-mib=12288 low-at=34 {end}"
                );
                assert!(text.contains(&line), "{text}");
                // The longest fits as well.
                assert_eq!(text.matches(&end).count(), 3, "{text}");
                let at: Vec<u64> = text
                    .lines()
                    .filter_map(|line| line.split("\tlane=0 at=").nth(1)?.strip_suffix("\tthis"))
                    .map(|at| at.parse().unwrap())
                    .collect();
                assert!(at.len() == 2 && at[0].abs_diff(at[1]) >= 100, "{text}");
            },
        );
    }

    /// Below the reserve a guest starts no command beside one that runs,
    /// and goes on when there is room again. The last lane always runs.
    #[test]
    fn a_guest_starts_no_cargo_command_while_its_reserve_is_short() {
        use std::sync::atomic::{AtomicBool, Ordering};
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(60);
        let late = || std::time::Instant::now() > deadline;
        let running = std::sync::Mutex::new(0);
        let short = || false;
        let (first, _) = start_step(&running, &short);
        let room = AtomicBool::new(false);
        let asked = std::sync::atomic::AtomicUsize::new(0);
        let started = AtomicBool::new(false);
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let roomy = || {
                    asked.fetch_add(1, Ordering::Relaxed);
                    room.load(Ordering::Relaxed)
                };
                let (_step, waited) = start_step(&running, &roomy);
                assert!(waited >= LOAN_POLL, "{waited:?}");
                started.store(true, Ordering::Relaxed);
            });
            while asked.load(Ordering::Relaxed) < 2 && !late() {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            let early = started.load(Ordering::Relaxed);
            room.store(true, Ordering::Relaxed);
            assert!(!early, "a second command started without room");
        });
        assert!(started.into_inner());
        assert_eq!(*running.lock().unwrap(), 1);
        // Nothing left to free memory: the next command runs.
        drop(first);
        let (_step, _) = start_step(&running, &short);
        assert_eq!(*running.lock().unwrap(), 1);
    }

    #[test]
    fn cargo_lane_renewal_preserves_the_base_split_width() {
        let mut grants = [None, Some(4), Some(4), Some(4)];
        assert!(!keep_cargo_lane(&mut grants, 2, || None));
        assert!(!keep_cargo_lane(&mut grants, 2, || None));
        assert!(keep_cargo_lane(&mut grants, 2, || panic!("at floor")));
        assert_eq!(grants.into_iter().flatten().sum::<usize>(), 4);
    }

    /// Groups start longest first by their commands' recorded times, one
    /// with an unrecorded command before all, ties in table order; the
    /// newest record of a command is its time.
    #[test]
    fn cargo_groups_start_longest_first() {
        let group = |key: &str, cmds: &[&str]| {
            (
                Some(key.to_string()),
                cmds.iter().map(|c| c.to_string()).collect::<Vec<_>>(),
            )
        };
        let groups = vec![
            group("ws", &["ws-test", "ws-clippy"]),
            group("a", &["a-test"]),
            group("mta", &["mta-test", "mta-clippy"]),
            group("b", &["b-test"]),
            group("new", &["new-test"]),
            group("c", &["c-test"]),
        ];
        let lines = [
            duration_line(900, "ws-test"),
            duration_line(5, "ws-clippy"),
            duration_line(30, "a-test"),
            duration_line(2000, "mta-test"),
            duration_line(9, "mta-clippy"),
            duration_line(999, "b-test"),
            duration_line(30, "b-test"),
            duration_line(30, "c-test"),
            "garbage".to_string(),
            duration_line(7, "c-test").replace('7', "x"),
        ];
        let took = |cmd: &str| recorded_duration(&lines, cmd);
        assert_eq!(took("b-test"), Some(30));
        assert_eq!(
            took("c-test"),
            Some(30),
            "an unreadable newest line is skipped"
        );
        assert_eq!(took("new-test"), None);
        assert!(start_order(&allocation::Alloc::new(0), &groups, &|cmd| took(cmd)).is_none());
        let order: Vec<usize> =
            start_order(&allocation::Alloc::UNLIMITED, &groups, &|cmd| took(cmd))
                .unwrap()
                .into_iter()
                .map(|(_, i)| i)
                .collect();
        assert_eq!(order, vec![4, 2, 0, 1, 3, 5]);
        assert!(
            start_order::<String, String>(&allocation::Alloc::new(0), &[], &|_| None)
                .unwrap()
                .is_empty()
        );
        // Nothing recorded, as in a check guest: the workspace, the listed
        // crates in their order, then the rest in table order. A record
        // still puts what lacks one first.
        let fresh = vec![
            group("(format check)", &["fmt"]),
            (None, vec!["ws-test".to_string()]),
            group("td-alloc", &["alloc-test"]),
            group("td-db", &["db-test"]),
            group("td-db-server", &["db-server-test"]),
            group("td-web", &["web-test"]),
        ];
        let order = |took: &dyn Fn(&str) -> Option<u64>| -> Vec<usize> {
            start_order(&allocation::Alloc::UNLIMITED, &fresh, &|cmd| took(cmd))
                .unwrap()
                .into_iter()
                .map(|(_, i)| i)
                .collect()
        };
        assert_eq!(order(&|_| None), [1, 4, 3, 5, 0, 2]);
        assert_eq!(
            order(&|cmd| (cmd == "db-server-test").then_some(9)),
            [1, 3, 5, 0, 2, 4]
        );
        let crates = discover_gate_crates(&repo_root()).unwrap();
        for name in LONGEST_GROUPS {
            let known = *name == "(no-std)" || crates.iter().any(|c| c.name == *name);
            assert!(known, "{name}");
        }
        // Never a digest, so never a toolchain key's file.
        assert!(!git_object_name(DURATIONS_KEY));
    }

    /// A listing error must RED rather than come back short: the caller's loop
    /// asserts every gate file maps, and over an empty list it asserts nothing.
    #[test]
    fn an_unreadable_gate_dir_is_an_error_not_an_empty_list() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-none").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        let got = gate_files(&root);
        std::fs::remove_dir_all(&root).ok();
        assert!(got.is_err(), "a missing gate dir must be an error: {got:?}");
    }

    #[test]
    fn the_host_gate_runs_every_crate_the_roster_names() {
        let root = repo_root();
        let names = gate_crate_names(&root).expect("the roster derives");
        assert!(!names.is_empty(), "the roster is empty");
        let cmds = cargo_test_cmds_all(&root).expect("the gate command list derives");
        for krate in &names {
            let manifest = format!("--manifest-path {krate}/Cargo.toml");
            for driver in ["cargo clippy", "cargo test"] {
                assert!(
                    cmds.iter()
                        .any(|c| cargo_driver(c, driver) && c.contains(&manifest)),
                    "host preflight never runs `{driver}` for {krate}"
                );
            }
        }
        for driver in [
            "cargo clippy --frozen --workspace -- -D unused",
            "cargo test --frozen --workspace",
        ] {
            assert!(
                cmds.iter().any(|c| c == driver),
                "host preflight drops `{driver}`"
            );
        }
        assert_eq!(
            cmds.len(),
            1 + 2 * (names.len() + 1) + discover_gate_crates(&root).unwrap().iter().filter(|k| {
                k.gate_test_args.as_deref().is_some_and(|args| args.strip_prefix("-- ") != k.test_args.as_deref() || k.test_args.is_none())
            }).count()
                + names
                    .iter()
                    .filter(
                        |name| no_std::declares(&allocation::Alloc::UNLIMITED, &root, name)
                            .unwrap()
                    )
                    .count()
                + discover_gate_crates(&root)
                    .unwrap()
                    .iter()
                    .filter(|k| k.native_compositor_tests)
                    .count(),
            "format, clippy/test per crate and workspace, distinct extra suites, no_std and native tests"
        );
        // The declared FLAGS, not just the command's presence. Without this,
        // deleting the `--all-targets` branch leaves every test green while
        // silently dropping the lint of nine crates' test targets — coverage
        // the old hand-written script at least stated where a reader could see
        // it.
        let crates = discover_gate_crates(&root).expect("the roster derives");
        for k in &crates {
            let clippy = cmds
                .iter()
                .find(|c| {
                    cargo_driver(c, "cargo clippy")
                        && c.contains(&format!("--manifest-path {}/Cargo.toml", k.name))
                })
                .map(String::as_str)
                .unwrap_or_default();
            let flags = clippy.strip_suffix(" -- -D unused").unwrap_or(clippy);
            assert_eq!(
                flags.ends_with(" --all-targets")
                    || clippy.contains(" gate-crates crypto-cargo clippy "),
                k.clippy_all_targets,
                "{}: --all-targets does not follow its declaration: `{clippy}`",
                k.name
            );
            let mut expected = crate_test_command(k).unwrap();
            let extra = k
                .gate_test_args
                .as_ref()
                .map(|args| format!("{expected} {args}"));
            if let Some(args) = &k.test_args {
                expected.push_str(" -- ");
                expected.push_str(args);
            }
            let mut tests = crate_tests(&cmds, &k.name);
            assert_eq!(tests.next_back(), Some(&expected));
            assert_eq!(tests.next(), extra.as_ref().filter(|cmd| **cmd != expected));
            assert_eq!(tests.next(), None);
        }
    }

    #[test]
    fn every_clippy_leg_denies_unused_code() {
        let root = repo_root();
        let cmds = cargo_test_cmds_all(&root).expect("the preflight list derives");
        {
            let tier = "cargo-test";
            let clippy: Vec<&String> = cmds
                .iter()
                .filter(|c| cargo_driver(c, "cargo clippy"))
                .collect();
            assert!(!clippy.is_empty(), "{tier} runs no clippy");
            for cmd in clippy {
                assert!(
                    cmd.ends_with(" -- -D unused")
                        || cmd.contains(" gate-crates crypto-cargo clippy "),
                    "{tier}: `{cmd}` lets unused code through"
                );
            }
        }
        let crypto: String = include_str!("crypto_build.rs")
            .chars()
            .filter(|ch| !ch.is_whitespace())
            .collect();
        assert!(crypto
            .contains(r#"ifaction=="clippy"{cmd.args(["--all-targets","--","-D","warnings"]);}"#));
    }

    #[test]
    fn rendered_preflight_shows_distinct_libtest_suffixes() {
        let base = "cargo test --frozen --manifest-path td-demo/Cargo.toml";
        let cmds = [
            CargoLeg::member(
                &allocation::Alloc::UNLIMITED,
                "td-demo",
                CargoAction::ExtraTest {
                    suffix: base.len() + 1,
                },
                format!("{base} -- --ignored"),
            )
            .unwrap(),
            CargoLeg::member(
                &allocation::Alloc::UNLIMITED,
                "td-demo",
                CargoAction::Test { suffix: None },
                base.into(),
            )
            .unwrap(),
        ];
        assert!(render_cargo_test(&cmds).contains("[also -- --ignored]"));
        let [extra, primary] = cmds;
        assert!(render_cargo_test(std::slice::from_ref(&extra)).contains("[also -- --ignored]"));
        assert!(render_cargo_test(&[primary, extra]).contains("[also -- --ignored]"));
    }

    #[test]
    fn distinct_binary_suites_survive_host_filters_and_thread_caps_run_once() {
        let root = repo_root();
        let host = cargo_test_cmds_all(&root).unwrap();
        for name in ["td-forge", "td-review", "td-update", "td-vm", "td-vm-guest"] {
            let tests: Vec<_> = host
                .iter()
                .filter(|cmd| {
                    cmd.starts_with("cargo test ") && cmd_manifest_crate(cmd) == Some(name)
                })
                .collect();
            assert_eq!(tests.len(), 2, "{name}");
            assert!(tests.iter().any(|cmd| cmd.ends_with(" --bins")));
            let args = declared_test_args(&host, name).unwrap();
            assert_eq!(
                args,
                match name {
                    "td-vm" => "--include-ignored --skip vm_integration_",
                    "td-forge" => "--include-ignored --test-threads=8 --skip forced:: --skip a_managed_worker_offers_a_small_slot",
                    _ => "--include-ignored",
                }
            );
        }
        for name in [
            "td-busd",
            "td-db",
            "td-db-server",
            "td-install",
            "td-layout",
        ] {
            assert_eq!(
                host.iter()
                    .filter(|cmd| cmd.starts_with("cargo test ")
                        && cmd_manifest_crate(cmd) == Some(name))
                    .count(),
                1
            );
            assert!(declared_test_args(&host, name)
                .unwrap()
                .starts_with("--test-threads="));
        }
    }

    #[test]
    fn trusted_test_root_is_opt_in() {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let _root_cleanup = crate::test_temp::TempDir::new(&format!(
            "td-root-roster-{}-{stamp:x}",
            std::process::id()
        ))
        .unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::create_dir(&root).unwrap();
        for (name, option) in [
            ("td-yes", "true"),
            ("td-no", "false"),
            ("td-profile", "\"shell\""),
            ("td-strict", "\"private\""),
        ] {
            let dir = root.join(name);
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(
                dir.join("Cargo.toml"),
                format!("[package]\n[package.metadata.td-gate]\ntrusted-test-root = {option}\n"),
            )
            .unwrap();
        }
        {
            let commands = cargo_test_cmds_all(&root).unwrap();
            for command in commands {
                assert_eq!(
                    command.contains("TD_TEST_TRUSTED_ROOT"),
                    command.starts_with("cargo test ")
                        && (command.contains("td-yes/Cargo.toml")
                            || command.contains("td-profile/Cargo.toml")
                            || command.contains("td-strict/Cargo.toml")),
                );
                if command.starts_with("cargo test ") && command.contains("td-strict/Cargo.toml") {
                    assert!(command.contains("TD_TEST_TRUSTED_ROOT.value=\"private\""));
                }
                if command.starts_with("cargo test ") && command.contains("td-profile/Cargo.toml") {
                    assert!(command.contains("TD_TEST_TRUSTED_ROOT.value=\"shell\""));
                }
                if command.starts_with("cargo test ") && command.contains("td-yes/Cargo.toml") {
                    assert_eq!(
                        command,
                        concat!(
                            "cargo test --frozen --manifest-path td-yes/Cargo.toml",
                            " --config 'env.TD_TEST_TRUSTED_ROOT.value=\"1\"'",
                            " --config 'env.TD_TEST_TRUSTED_ROOT.force=true'",
                        )
                    );
                }
            }
        }
        for invalid in ["1", "yes", "\"true\"", ""] {
            assert!(parse_gate_crate(
                "td-x",
                &format!("[package.metadata.td-gate]\ntrusted-test-root = {invalid}\n"),
            )
            .is_err());
        }
    }

    #[test]
    fn the_vector_suites_command_optimises_its_tests() {
        let command = |name: &str| {
            crate_test_command(&GateCrate {
                name: name.into(),
                ..GateCrate::default()
            })
            .unwrap()
        };
        assert_eq!(
            command("td-primitives"),
            "cargo test --frozen --manifest-path td-primitives/Cargo.toml \
             --config profile.test.opt-level=2"
        );
        assert_eq!(
            command("td-fs"),
            "cargo test --frozen --manifest-path td-fs/Cargo.toml"
        );
    }

    /// Only td-agent's fixture build leaves its other unit tests to the
    /// ordinary run.
    #[test]
    fn the_unit_filter_is_td_agents_alone() {
        assert_eq!(fixture_units("td-agent"), Some("key::"));
        for krate in ["td-editor", "td-pass"] {
            assert_eq!(fixture_units(krate), None, "{krate}");
        }
        let Ok(roster) = discover_gate_crates(&repo_root()) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        for krate in roster.iter().filter(|k| k.native_fixture_feature.is_some()) {
            let filtered = fixture_units(&krate.name).is_some();
            assert_eq!(filtered, krate.name == "td-agent", "{}", krate.name);
        }
    }

    #[test]
    fn native_compositor_tests_follow_metadata_without_widening_consumers() {
        let prefix = "[package.metadata.td-gate]\nnative-compositor-tests = true\n";
        let feature = "native-compositor-fixture-feature";
        assert_eq!(
            parse_gate_crate(
                "td-x",
                &format!("{prefix}{feature} = \"test-file-barrier\"\n")
            )
            .unwrap()
            .native_fixture_feature
            .as_deref(),
            Some("test-file-barrier")
        );
        for value in ["", "a,b", "a b", "../a", "a/b", "é", "--features=bad"] {
            assert!(
                parse_gate_crate("td-x", &format!("{prefix}{feature} = \"{value}\"\n")).is_err()
            );
        }
        assert!(parse_gate_crate(
            "td-x",
            &format!("[package.metadata.td-gate]\n{feature} = \"x\"\n")
        )
        .is_err());
        assert_eq!(
            cmd_manifest_crate(concat!(
                "'/repo/--manifest-path td-decoy/tool' gate-crates native-compositor ",
                "--manifest-path td-editor/Cargo.toml"
            )),
            Some("td-editor")
        );
        let root = repo_root();
        let Ok(roster) = discover_gate_crates(&root) else {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        };
        let native = |commands: Vec<String>| -> Vec<String> {
            commands
                .into_iter()
                .filter(|c| c.contains(" gate-crates native-compositor "))
                .collect()
        };
        let host = native(cargo_test_cmds_all(&root).unwrap());
        let declared: Vec<_> = roster
            .iter()
            .filter(|k| k.native_compositor_tests)
            .map(|k| k.name.as_str())
            .collect();
        assert_eq!(
            host.iter()
                .filter_map(|c| cmd_manifest_crate(c))
                .collect::<Vec<_>>(),
            declared
        );
        assert!(declared.contains(&"td-editor"));
        // td-photo, which no crate reads, shows the declaration widening
        // nothing; the editor's readers (td-news) bring other consumers.
        assert!(declared.contains(&"td-photo"));
        let plan = super::cargo_test_cmds(
            &allocation::Alloc::UNLIMITED,
            None,
            &root,
            &["td-photo/src/main.rs".into()],
        )
        .unwrap();
        let photo = plan.iter().map(|leg| leg.line.clone()).collect::<Vec<_>>();
        assert_eq!(
            native(photo.clone()),
            host.iter()
                .filter(|c| cmd_manifest_crate(c) == Some("td-photo"))
                .cloned()
                .collect::<Vec<_>>()
        );
        assert!(!photo
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-compositor")));
        assert!(render_cargo_test(&plan).contains("[native compositor tool + tests]"));
        let compositor = cargo_test_cmds(&root, &["td-compositor/src/main.rs".into()]).unwrap();
        assert_eq!(native(compositor), host);
        assert!(
            native(cargo_test_cmds(&root, &["td-review/src/main.rs".into()]).unwrap()).is_empty()
        );
        for invalid in ["1", "yes", "\"true\"", ""] {
            assert!(parse_gate_crate(
                "td-x",
                &format!("[package.metadata.td-gate]\nnative-compositor-tests = {invalid}\n")
            )
            .is_err());
        }
        assert!(
            !parse_gate_crate("td-x", "[package]\n")
                .unwrap()
                .native_compositor_tests
        );
    }

    #[test]
    fn command_timings_bind_a_lane_to_a_run_and_skip_invalid_fields() {
        use std::time::Duration;
        let root = crate::test_temp::TempDir::new("td-command-times").unwrap();
        let journal = crate::verdict_journal::Journal::new(root.join("shared"));
        let attempt = Attempt {
            lane: 3,
            offset: Duration::from_millis(13),
            elapsed: Duration::from_millis(412),
            status: 101,
            native: Default::default(),
        };
        let run = u128::MAX;
        for cmd in [
            "bad\tfield",
            "bad\nrow",
            "bad\rrow",
            "cargo test --frozen --workspace",
        ] {
            attempt.record(&allocation::Alloc::UNLIMITED, &journal, run, cmd);
        }
        assert_eq!(
            journal.read_lines("command-times"),
            [format!(
                "{run}\t3\t13\t412\t101\t-\t0\t0\tcargo test --frozen --workspace"
            )]
        );
        assert!(journal.read_lines(DURATIONS_KEY).is_empty());
    }

    #[test]
    fn native_consumers_share_one_fresh_build_per_preflight() {
        use std::fs;
        let root = crate::test_temp::TempDir::new("td-native-preflight").unwrap();
        let mut cmds = Vec::new();
        for name in ["td-compositor", "td-first", "td-second"] {
            let dir = root.join(name);
            let native = name != "td-compositor";
            let manifest = format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\
                 [package.metadata.td-gate]\nnative-compositor-tests = {native}\n[workspace]\n"
            );
            fs::create_dir_all(dir.join("src")).unwrap();
            fs::write(dir.join("Cargo.toml"), &manifest).unwrap();
            fs::write(
                dir.join("Cargo.lock"),
                format!("version = 4\n\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"),
            )
            .unwrap();
            fs::write(dir.join("src/main.rs"), "fn main() {}").unwrap();
            if !native {
                fs::write(
                    dir.join("build.rs"),
                    r#"
                    use std::io::Write;
                    fn main() {
                        std::fs::OpenOptions::new().create(true).append(true).open("builds")
                            .unwrap().write_all(b"x").unwrap();
                    }
                "#,
                )
                .unwrap();
                continue;
            }
            fs::create_dir(dir.join("tests")).unwrap();
            fs::write(
                dir.join("tests/control_process.rs"),
                format!(
                    r#"
                mod native_compositor {{
                    #[test]
                    #[ignore]
                    fn records_tool() {{
                        let tool = std::env::var("TD_TEST_COMPOSITOR").unwrap();
                        assert!(std::path::Path::new(&tool).is_file());
                        std::fs::write({:?}, tool).unwrap();
                    }}
                }}
            "#,
                    dir.join("ran")
                ),
            )
            .unwrap();
            cmds.push(
                native_compositor_command(&parse_gate_crate(name, &manifest).unwrap()).unwrap(),
            );
        }
        let builds = root.join("td-compositor/builds");
        let shared = root.join(".td-build-cache/shared");
        let history = shared.join("command-times");
        preflight_git(&root, &["init", "-q"], None).unwrap();
        fs::write(
            root.join(".gitignore"),
            ".td-build-cache/\ntarget/\nbuilds\nran\n",
        )
        .unwrap();
        for expected in ["x", "xx"] {
            assert_eq!(run_cargo_groups_with(&root, &cmds, false, Some(&shared)), 0);
            assert_eq!(fs::read_to_string(&builds).unwrap(), expected);
            let recorded = fs::read_to_string(&history).unwrap();
            assert_eq!(recorded.lines().count(), 2 * expected.len());
            assert_eq!(recorded.matches("\tbuild\t").count(), expected.len());
            assert_eq!(recorded.matches("\tlookup\t").count(), expected.len());
            for line in recorded.lines() {
                let fields: Vec<_> = line.split('\t').collect();
                assert_eq!(fields.len(), 9);
                assert_eq!(fields[0], "7");
                assert_eq!(fields[4], "0");
                assert!(fields[8].starts_with("td-builder gate-crates native-compositor "));
                let millis = |i: usize| fields[i].parse::<u128>().unwrap();
                assert!(millis(6) + millis(7) <= millis(3));
            }
            let tool = fs::read_to_string(root.join("td-first/ran")).unwrap();
            assert_eq!(
                fs::read_to_string(root.join("td-second/ran")).unwrap(),
                tool
            );
            assert!(!Path::new(&tool).exists());
            for name in ["td-first", "td-second"] {
                fs::remove_file(root.join(name).join("ran")).unwrap();
            }
        }
        if preflight_host(&root).is_some() {
            assert_eq!(run_cargo_groups_with(&root, &cmds, true, Some(&shared)), 0);
            assert_eq!(fs::read_to_string(&builds).unwrap(), "xx");
            assert_eq!(fs::read_to_string(&history).unwrap().lines().count(), 4);
            assert!(!root.join("td-first/ran").exists());
            assert!(!root.join("td-second/ran").exists());
        }
        fs::write(
            root.join("td-compositor/src/main.rs"),
            "compile_error!(\"broken\");",
        )
        .unwrap();
        assert_ne!(run_cargo_groups_with(&root, &cmds, false, Some(&shared)), 0);
        let recorded = fs::read_to_string(&history).unwrap();
        assert_eq!(recorded.lines().count(), 6);
        assert_eq!(recorded.matches("\tbuild\t").count(), 3);
        assert_eq!(recorded.matches("\tlookup\t").count(), 3);
        for line in recorded.lines().skip(4) {
            let fields: Vec<_> = line.split('\t').collect();
            assert_ne!(fields[4], "0");
            assert_eq!(fields[7], "0");
        }
        assert_eq!(fs::read_to_string(builds).unwrap(), "xxx");
        assert!(!root.join("td-first/ran").exists());
        assert!(!root.join("td-second/ran").exists());
        assert!(fs::read_dir(root.join("target")).unwrap().next().is_none());
    }

    #[test]
    fn native_tool_declaration_is_a_reader_edge_without_shared_sources() {
        let root = crate::test_temp::TempDir::new("td-native-reader").unwrap();
        for (name, native) in [("td-compositor", false), ("td-consumer", true)] {
            let base = root.join(name);
            std::fs::create_dir_all(base.join("src")).unwrap();
            std::fs::write(base.join("src/main.rs"), "fn main() {}\n").unwrap();
            std::fs::write(
                base.join("Cargo.toml"),
                format!(
                    "[package]\n[package.metadata.td-gate]\nnative-compositor-tests = {native}\n"
                ),
            )
            .unwrap();
        }
        let roster = discover_gate_crates(&root).unwrap();
        let readers = crate_readers(&root, &roster).unwrap();
        assert!(readers.contains(&("td-compositor".into(), vec!["td-consumer".into()])));
        assert!(readers.contains(&("td-consumer".into(), vec![])));
        let mut selected = vec!["td-compositor".into()];
        close_over_readers(&mut selected, &readers);
        assert!(selected.contains(&"td-consumer".into()));
        let commands = cargo_test_cmds(&root, &["td-consumer/src/main.rs".into()]).unwrap();
        assert!(commands
            .iter()
            .any(|c| c.contains(" gate-crates native-compositor ")));
        assert!(!commands
            .iter()
            .any(|c| cmd_manifest_crate(c) == Some("td-compositor")));
    }

    /// The declaration parser, over manifest TEXT so its cases are literals
    /// rather than a fixture tree.
    #[test]
    fn a_crate_declares_how_it_is_gated_and_a_typo_reds() {
        // Absent block: the defaults, which is what most crates want and what
        // makes adding a crate a zero-central-edit act.
        let bare = "[package]\nname = \"td-x\"\n\n[workspace]\n";
        let got = parse_gate_crate("td-x", bare).expect("defaults");
        assert!(!got.clippy_all_targets);
        assert!(got.trusted_test_root.is_none());
        assert_eq!(got.test_args, None);
        assert_eq!(got.gate_test_args, None);

        // All three keys, with the trailing comments these manifests write.
        // `test-args` and `gate-test-args` are read INDEPENDENTLY: they land on
        // different argument planes (after `--` and before it) and feed
        // distinct test invocations when the resulting arguments differ.
        let full = "[package.metadata.td-gate]\n\
                    clippy-all-targets = true # lints test targets too\n\
                    test-args = \"--include-ignored\" # the host preflight's tier\n\
                    gate-test-args = \"--bins\" # the additional suite\n";
        let got = parse_gate_crate("td-x", full).expect("declared");
        assert!(got.clippy_all_targets);
        assert_eq!(got.test_args.as_deref(), Some("--include-ignored"));
        assert_eq!(got.gate_test_args.as_deref(), Some("--bins"));

        // Either alone leaves the other at its default.
        let only_gate = "[package.metadata.td-gate]\ngate-test-args = \"--bins\"\n";
        let got = parse_gate_crate("td-x", only_gate).expect("declared");
        assert_eq!(got.gate_test_args.as_deref(), Some("--bins"));
        assert_eq!(got.test_args, None);
        let only_host = "[package.metadata.td-gate]\ntest-args = \"--include-ignored\"\n";
        let got = parse_gate_crate("td-x", only_host).expect("declared");
        assert_eq!(got.test_args.as_deref(), Some("--include-ignored"));
        assert_eq!(got.gate_test_args, None);

        // Every spelling cargo accepts for the SAME table is the same table
        // here. Each of these was a silent default before review found it.
        for ok in [
            "[package.metadata.td-gate] # how this crate is gated\nclippy-all-targets = true\n",
            "[ package.metadata.td-gate ]\nclippy-all-targets = true\n",
        ] {
            assert!(
                parse_gate_crate("td-x", ok)
                    .expect("accepted spelling")
                    .clippy_all_targets,
                "{ok:?} declares the flag and must be read"
            );
        }
        // A quoted segment names the same table to cargo, and used to be
        // folded here for that reason. Roster manifests now keep headers
        // bare so the dependency reader can be exact, so the spelling reds by
        // name rather than being read or silently dropped.
        assert!(
            parse_gate_crate(
                "td-x",
                "[package.metadata.\"td-gate\"]\nclippy-all-targets = true\n"
            )
            .is_err_and(|e| e.contains("bare")),
            "a quoted header is refused, not folded"
        );
        // …and every NEAR MISS reds rather than declaring nothing, including the
        // dotted and inline-table spellings this parser does not read.
        for miss in [
            "[package.metadata.td-gat]\nclippy-all-targets = true\n",
            "[package.metadata.td-gate2]\nclippy-all-targets = true\n",
            "[package.metadata.td_gate]\nclippy-all-targets = true\n",
            "[package.metadata.TD-GATE]\nclippy-all-targets = true\n",
            "[package.metadata]\ntd-gate.clippy-all-targets = true\n",
            "[package.metadata]\ntd-gate = { clippy-all-targets = true }\n",
        ] {
            assert!(parse_gate_crate("td-x", miss).is_err(), "{miss:?} must red");
        }
        // The dotted and inline-table spellings are folded the same way the
        // header is — case, `_`, and quoting anywhere in the key.
        for miss in [
            "[package.metadata]\ntd_gate = { clippy-all-targets = true }\n",
            "[package.metadata]\ntd_gate.clippy-all-targets = true\n",
            "[package.metadata]\nTD-GATE = { clippy-all-targets = true }\n",
            "[package.metadata]\n\"td-gate\".clippy-all-targets = true\n",
            // TOML ignores whitespace around a dotted key's parts, and the
            // header path folds it, so this path must too.
            "[package.metadata]\ntd-gate . clippy-all-targets = true\n",
            "[[package.metadata.td-gate]]\nclippy-all-targets = true\n",
        ] {
            assert!(parse_gate_crate("td-x", miss).is_err(), "{miss:?} must red");
        }

        // An unrelated table under `[package.metadata]` is still nobody's
        // business but its owner's.
        let docs = "[package.metadata.docs.rs]\nall-features = true\n";
        assert!(parse_gate_crate("td-x", docs).is_ok(), "{docs:?}");

        // A declared value reaches a `sh -c` string, so a shell metacharacter
        // is refused rather than quoted.
        for evil in [
            "[package.metadata.td-gate]\ntest-args = \"--x; rm -rf /\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--x $(id)\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--x `id`\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--x && id\"\n",
        ] {
            assert!(parse_gate_crate("td-x", evil).is_err(), "{evil:?} must red");
        }
        // …and so is a cargo config or unstable flag, which would reach past
        // the lock guard from inside a gate command (the subagent's channel).
        for reach in [
            "[package.metadata.td-gate]\ntest-args = \"--config some/file.toml\"\n",
            "[package.metadata.td-gate]\ntest-args = \"--config=paths.x\"\n",
            "[package.metadata.td-gate]\ngate-test-args = \"--bins -Zconfig-include\"\n",
            "[package.metadata.td-gate]\ngate-test-args = \"-Z unstable-options\"\n",
        ] {
            assert!(
                parse_gate_crate("td-x", reach).is_err_and(|e| e.contains("--config")),
                "{reach:?} must red"
            );
        }

        // A trailing comment on the HEADER does not hide the block…
        let commented = "[package.metadata.td-gate] # how this crate is gated\n\
                         clippy-all-targets = true\n";
        assert!(
            parse_gate_crate("td-x", commented)
                .expect("commented")
                .clippy_all_targets
        );
        // …a bool tolerates the comment a string already did, space or not…
        let tight = "[package.metadata.td-gate]\nclippy-all-targets = true#no space\n";
        assert!(
            parse_gate_crate("td-x", tight)
                .expect("tight")
                .clippy_all_targets
        );
        // …and a NEAR-MISS header reds rather than declaring nothing, which is
        // the one way the per-key strictness below could be talked out of.
        for miss in [
            "[package.metadata.td-gat]\nclippy-all-targets = true\n",
            "[package.metadata.td-gate2]\nclippy-all-targets = true\n",
        ] {
            assert!(parse_gate_crate("td-x", miss).is_err(), "{miss:?} must red");
        }

        // A later section ENDS the block, so a key below it is not ours…
        let after = "[package.metadata.td-gate]\nclippy-all-targets = true\n\
                     [profile.release]\nclippy-all-targets = false\n";
        assert!(
            parse_gate_crate("td-x", after)
                .expect("scoped")
                .clippy_all_targets
        );
        // …and neither is a different metadata table.
        let other = "[package.metadata.docs.rs]\nclippy-all-targets = true\n";
        assert!(
            !parse_gate_crate("td-x", other)
                .expect("other")
                .clippy_all_targets
        );

        // Every malformed shape REDS rather than reading as a default. A typo
        // that parsed as "no flag" would silently drop lint coverage, which is
        // the failure the whole roster exists to stop.
        for bad in [
            "[package.metadata.td-gate]\nclipy-all-targets = true\n",
            "[package.metadata.td-gate]\nclippy-all-targets = yes\n",
            "[package.metadata.td-gate]\nclippy-all-targets\n",
            "[package.metadata.td-gate]\ntest-args = --include-ignored\n",
            "[package.metadata.td-gate]\ntest-args = \"\"\n",
            "[package.metadata.td-gate]\ntest-args = \"unterminated\n",
        ] {
            assert!(parse_gate_crate("td-x", bad).is_err(), "{bad:?} must red");
        }
    }

    /// Discovery is over the TREE, so a crate joins the gate by existing — and
    /// a `td-*` directory that is not a crate does not join it by name alone.
    #[test]
    fn a_new_crate_joins_the_roster_by_existing() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-discover").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-new")).unwrap();
        std::fs::write(
            root.join("td-new/Cargo.toml"),
            "[package]\nname = \"td-new\"\n",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("td-loud")).unwrap();
        std::fs::write(
            root.join("td-loud/Cargo.toml"),
            "[package]\n[package.metadata.td-gate]\nclippy-all-targets = true\n",
        )
        .unwrap();
        // A `td-*` directory that is NOT a crate, and a crate that is not `td-*`
        // — `net` is the external-dependency tier and must never be gated here.
        std::fs::create_dir_all(root.join("td-notacrate")).unwrap();
        std::fs::create_dir_all(root.join("net")).unwrap();
        std::fs::write(
            root.join("net/Cargo.toml"),
            "[package]\nname = \"td-net\"\n",
        )
        .unwrap();

        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        let got = got.expect("discovery");
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["td-loud", "td-new"], "alphabetical, crates only");
        assert!(got
            .iter()
            .any(|c| c.name == "td-loud" && c.clippy_all_targets));
        assert!(got
            .iter()
            .any(|c| c.name == "td-new" && !c.clippy_all_targets));
    }

    /// A crate the roster discovered, that no arm above maps, still reaches the
    /// preflight that COMPILES it.
    ///
    /// Deriving the roster is only half of "a crate joins the gate by existing";
    /// the other half is being selected. A branch touching only a new crate used
    /// to take the catch-all, which runs the behavioural tier and NOT the cargo
    /// preflight — so the new crate's lock guard, tests and clippy were listed
    /// in the roster and never executed. Found in review.
    #[test]
    fn a_new_crate_selects_the_preflight_that_compiles_it() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-select").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-fresh/src")).unwrap();
        std::fs::write(
            root.join("td-fresh/Cargo.toml"),
            "[package]\nname = \"td-fresh\"\n",
        )
        .unwrap();

        let roster = discover_gate_crates(&root);
        let mut mine = Selection::default();
        map_path(&root, &roster, "td-fresh/src/main.rs", &mut mine);
        // A path in NO discovered crate must keep the catch-all exactly, or this
        // arm has become a second catch-all that runs cargo for anything. Not a
        // Rust file: an unmapped one takes the preflight for its format check.
        let mut other = Selection::default();
        map_path(&root, &roster, "who/knows.txt", &mut other);
        let mut stray_rust = Selection::default();
        map_path(&root, &roster, "who/knows.rs", &mut stray_rust);
        // …and a crate whose name is only a PREFIX of the discovered one is a
        // different crate.
        let mut near = Selection::default();
        map_path(&root, &roster, "td-fresher/README", &mut near);
        std::fs::remove_dir_all(&root).ok();

        assert!(
            mine.preflights.iter().any(|x| x == "cargo-test"),
            "a new crate must reach its own preflight: {:?}",
            mine.preflights
        );
        assert!(
            mine.targets.iter().any(|x| x == "check"),
            "and keep the catch-all's target: {:?}",
            mine.targets
        );
        assert!(
            !other.preflights.iter().any(|x| x == "cargo-test"),
            "an unmapped non-crate path must not: {:?}",
            other.preflights
        );
        assert!(
            !near.preflights.iter().any(|x| x == "cargo-test"),
            "td-fresher is not td-fresh: {:?}",
            near.preflights
        );
        assert!(
            stray_rust.preflights.iter().any(|x| x == "cargo-test"),
            "an unmapped Rust file reaches the format check: {:?}",
            stray_rust.preflights
        );
    }

    /// A `td-`-prefixed thing that is NOT a crate leaves the roster alone.
    ///
    /// Discovery judges a name only after it knows the entry is a directory
    /// holding a manifest. Asking in the other order made a stray `td-notes.txt`
    /// — or a `td-sh.orig` backup — an error that reds every check on the
    /// branch, which is a new failure mode rather than a guard. Found in the
    /// confirmation pass.
    #[test]
    fn a_stray_td_entry_does_not_red_the_roster() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-stray").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-real")).unwrap();
        std::fs::write(root.join("td-real/Cargo.toml"), "[package]\n").unwrap();
        // A scratch FILE, and a backup DIRECTORY with no manifest in it. Both
        // carry a `.` that a crate directory may not, and neither is a crate.
        std::fs::write(root.join("td-notes.txt"), "scratch\n").unwrap();
        std::fs::create_dir_all(root.join("td-sh.orig")).unwrap();

        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        let got = got.expect("a stray td- entry must not red the roster");
        let names: Vec<&str> = got.iter().map(|c| c.name.as_str()).collect();
        assert_eq!(names, ["td-real"]);
    }

    /// …but a crate-SHAPED directory under a name no command can spell is
    /// refused rather than gated: the alternative is running cargo against a
    /// backup copy of a crate.
    #[test]
    fn a_crate_under_an_unusable_name_is_refused() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-badname").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(root.join("td-real")).unwrap();
        std::fs::write(root.join("td-real/Cargo.toml"), "[package]\n").unwrap();
        std::fs::create_dir_all(root.join("td-sh.orig")).unwrap();
        std::fs::write(root.join("td-sh.orig/Cargo.toml"), "[package]\n").unwrap();

        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        assert!(
            got.is_err(),
            "a crate-shaped `td-sh.orig` must red: {got:?}"
        );
    }

    /// An EMPTY discovery is refused rather than returned: the preflight's loop
    /// over nothing exits 0 having compiled nothing at all.
    #[test]
    fn an_empty_gate_roster_is_an_error() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-empty").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        std::fs::create_dir_all(&root).unwrap();
        let got = discover_gate_crates(&root);
        std::fs::remove_dir_all(&root).ok();
        assert!(got.is_err(), "an empty roster must red: {got:?}");
    }

    /// The workspace lock's expected package count follows the members list
    /// rather than being a number written twice, and it must agree with the
    /// lock actually committed.
    #[test]
    fn the_workspace_lock_count_follows_the_members_list() {
        let root = repo_root();
        let members = workspace_member_count(&root).expect("members");
        let lock = std::fs::read_to_string(root.join("Cargo.lock")).expect("Cargo.lock");
        let packages = lock.lines().filter(|l| l.trim() == "[[package]]").count();
        assert_eq!(
            members, packages,
            "the members list and the committed workspace lock disagree"
        );

        let _bad_cleanup = crate::test_temp::TempDir::new("td-gate-members").unwrap();
        let bad = _bad_cleanup.join("fixture");
        std::fs::remove_dir_all(&bad).ok();
        std::fs::create_dir_all(&bad).unwrap();
        std::fs::write(bad.join("Cargo.toml"), "[workspace]\nresolver = \"2\"\n").unwrap();
        let got = workspace_member_count(&bad);
        std::fs::remove_dir_all(&bad).ok();
        assert!(got.is_err(), "a manifest with no members must red: {got:?}");
    }

    #[test]
    fn other_roster_consumers_cannot_inherit_crypto() {
        let source = repo_root();
        if !source.join("td-crypto/Cargo.toml").exists() {
            return;
        }
        let _temp_cleanup = crate::test_temp::TempDir::new("td-crypto-consumers").unwrap();
        let temp = _temp_cleanup.join("fixture");
        std::fs::create_dir(&temp).unwrap();
        std::fs::create_dir(temp.join(".cargo")).unwrap();
        std::fs::copy(
            source.join(".cargo/config.toml"),
            temp.join(".cargo/config.toml"),
        )
        .unwrap();
        std::fs::write(
            temp.join("Cargo.toml"),
            "[workspace]\nmembers = [\"builder\"]\n",
        )
        .unwrap();
        // The admitted sources and every sibling their manifests name, dev
        // ones included (td-primitives' td-source-scan), which the roster
        // check requires to exist though no admitted crate's selected graph
        // contains them.
        let mut pending: Vec<String> = crate::crypto_policy::LOCAL_SOURCES
            .iter()
            .map(|name| name.to_string())
            .collect();
        let mut copied: Vec<String> = Vec::new();
        while let Some(name) = pending.pop() {
            if copied.contains(&name) {
                continue;
            }
            let manifest = std::fs::read_to_string(source.join(&name).join("Cargo.toml")).unwrap();
            let (deps, dev) = manifest_path_dependencies(&name, &manifest).unwrap();
            pending.extend(deps.into_iter().chain(dev));
            std::fs::create_dir(temp.join(&name)).unwrap();
            std::fs::write(temp.join(&name).join("Cargo.toml"), manifest).unwrap();
            copied.push(name);
        }
        assert!(copied.iter().any(|name| name == "td-source-scan"));
        assert!(dependency_free_locks(&temp).is_ok());
        for (name, dep) in crate::crypto_policy::ADMITTED
            .iter()
            .map(|dep| ("td-reader", *dep))
            .chain([("td-indirect", "td-reader")])
        {
            std::fs::create_dir_all(temp.join(name)).unwrap();
            std::fs::write(temp.join(name).join("Cargo.toml"), format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\n[dependencies]\n{dep} = {{ path = \"../{dep}\" }}\n"
            )).unwrap();
            assert!(dependency_free_locks(&temp).is_err_and(|e| e.contains("crypto")));
        }
    }

    #[test]
    fn only_the_named_crates_may_depend_on_td_fido() {
        for krate in FIDO_DEPENDENTS {
            assert_eq!(refuse_fido_dependent(krate, "td-fido"), Ok(()));
        }
        assert!(refuse_fido_dependent("td-pass", "td-secret").is_ok());
        for krate in ["td-pass", "td-portal", "td-firstboot", "td-fidox"] {
            assert!(refuse_fido_dependent(krate, "td-fido")
                .is_err_and(|e| e.contains("td-fido/DESIGN.md")));
        }
        // The tree as committed passes.
        let root = repo_root();
        let roster = discover_gate_crates(&root).expect("the tree's gate roster");
        assert!(roster.iter().any(|krate| krate.name == "td-fido"));
        for krate in &roster {
            for dep in &krate.path_dependencies {
                assert_eq!(refuse_fido_dependent(&krate.name, dep), Ok(()));
            }
        }
    }

    /// Every `td-*` crate in the tree reaches BOTH rosters.
    ///
    /// Both are derived from one scan, so this cannot fail today — which is the
    /// point: it is what replaces the AGENTS.md instruction to remember two
    /// tables, and it reds if a future filter is added to one roster and not
    /// the other. `td-install` landed guarded but uncompiled once already.
    #[test]
    fn every_td_crate_in_the_tree_is_gated() {
        let root = repo_root();
        let locks = gate_locks();
        let cmds = gate_cmds();
        let mut seen = 0usize;
        for entry in std::fs::read_dir(&root).expect("repo root") {
            let name = entry
                .expect("entry")
                .file_name()
                .to_string_lossy()
                .into_owned();
            if !name.starts_with("td-") || !root.join(&name).join("Cargo.toml").is_file() {
                continue;
            }
            seen = seen.saturating_add(1);
            let lock = format!("{name}/Cargo.lock");
            assert!(
                locks.iter().any(|(l, _)| *l == lock),
                "{name} is a crate in the tree but {lock} is not guarded"
            );
            let manifest = format!("--manifest-path {name}/Cargo.toml");
            for driver in ["cargo test", "cargo clippy"] {
                assert!(
                    cmds.iter()
                        .any(|c| cargo_driver(c, driver) && c.contains(&manifest)),
                    "{name} has no `{driver}` command — its lints and tests never run"
                );
            }
        }
        // A positive control: a scan that found nothing would pass every
        // assertion above without checking a single crate.
        assert!(seen > 1, "the tree scan found {seen} td-* crates");
    }

    /// Reject both forms of undeclared dependency.
    #[test]
    fn the_dependency_free_guard_reds_on_a_crate_and_on_a_source_line() {
        let lock = "td-review/Cargo.lock";
        let own = |allowed: &[&str]| LockMembers::Roster {
            own: "td-review".to_string(),
            allowed: allowed.iter().map(|s| s.to_string()).collect(),
        };
        assert!(dependency_free(lock, "[[package]]\nname = \"td-review\"\n", &own(&[])).is_ok());
        let two = dependency_free(
            lock,
            "[[package]]\nname = \"td-review\"\n\n[[package]]\nname = \"ureq\"\n",
            &own(&["td-vm"]),
        );
        assert!(
            two.is_err_and(|e| e.contains("lists package `ureq`")),
            "a second crate must red"
        );
        // A path dependency on another roster crate is the one shape admitted
        // beyond the crate's own package, and only while that crate is on the
        // roster: the same text reds against a roster that lacks it.
        let sibling = "[[package]]\nname = \"td-review\"\nversion = \"0.1.0\"\n\
                       dependencies = [\n \"td-vm\",\n]\n\n\
                       [[package]]\nname = \"td-vm\"\nversion = \"0.1.0\"\n";
        assert!(dependency_free(lock, sibling, &own(&["td-vm"])).is_ok());
        assert!(dependency_free(lock, sibling, &own(&[])).is_err_and(|e| e.contains("`td-vm`")));
        // The engine workspace's members are shared SOURCE to a target crate,
        // never a package in its lock.
        let engine = "[[package]]\nname = \"td-engine\"\n\n[[package]]\nname = \"td-review\"\n";
        assert!(dependency_free(lock, engine, &own(&["td-vm"]))
            .is_err_and(|e| e.contains("`td-engine`")));
        let sourced = dependency_free(
            lock,
            "[[package]]\nname = \"ureq\"\nsource = \"registry+https://example.invalid\"\n",
            &own(&[]),
        );
        assert!(
            sourced.is_err_and(|e| e.contains("external `source = `")),
            "a registry crate must red on its source line, before any name check"
        );
        assert!(
            dependency_free(lock, "", &own(&[])).is_err(),
            "an empty lock is not a pass"
        );
        assert!(
            dependency_free(lock, "[[package]]\nname = \"td-vm\"\n", &own(&["td-vm"]))
                .is_err_and(|e| e.contains("its own package")),
            "a lock that omits the crate itself is not that crate's lock"
        );
        assert!(
            dependency_free(lock, "[[package]]\nversion = \"0.1.0\"\n", &own(&[])).is_err(),
            "a nameless package is malformed, not absent"
        );
        assert!(
            dependency_free(lock, "[[package]]\nname = \"\"\n", &LockMembers::Count(1))
                .is_err_and(|e| e.contains("not a quoted package name")),
            "an empty name is not a package"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-vm\"\n\"sou\\u0072ce\" = \"registry+https://x\"\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("escape")),
            "an escaped key is refused unread"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\n",
                &own(&["td-vm"])
            )
            .is_err_and(|e| e.contains("does not list `td-vm`")),
            "a lock missing a declared sibling is stale, not a pass"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\n[[package]]\nname = \"td-review\"\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("twice")),
            "a name listed twice is malformed"
        );
        // Spellings cargo accepts but never writes read the same as cargo's
        // own, rather than as silence.
        assert!(dependency_free(
            lock,
            "[[ package ]] # note\nname='td-review' # note\n",
            &own(&[])
        )
        .is_ok());
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\nsource='registry+x'\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("external `source = `")),
            "a literal-string source line is a source line"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\n\"source\" = \"registry+x\"\n",
                &own(&[])
            )
            .is_err_and(|e| e.contains("external `source = `")),
            "a quoted source key is a source key"
        );
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\"\nname = \"td-vm\"\n",
                &own(&["td-vm"])
            )
            .is_err_and(|e| e.contains("two names")),
            "a second name in one block is malformed, not a second package"
        );
        for table in ["[metadata]\n", "[[patch.unused]]\nname = \"td-vm\"\n"] {
            let text = format!("[[package]]\nname = \"td-review\"\n\n{table}");
            assert!(
                dependency_free(lock, &text, &own(&[])).is_err_and(|e| e.contains("table")),
                "a dependency-free lock has no `{table}`"
            );
        }
        assert!(
            dependency_free(
                lock,
                "[[package]]\nname = \"td-review\" trailing\n",
                &own(&[])
            )
            .is_err(),
            "a name line with trailing text is refused, not truncated"
        );
        // The workspace root carries three path members, and a fourth is the
        // shape that must red there.
        let three =
            "[[package]]\nname = \"a\"\n[[package]]\nname = \"b\"\n[[package]]\nname = \"c\"\n";
        assert!(dependency_free("Cargo.lock", three, &LockMembers::Count(3)).is_ok());
        assert!(dependency_free("Cargo.lock", three, &LockMembers::Count(1)).is_err());

        // Every roster entry against the real guard, including the read. This
        // is the enforcement of AGENTS.md's dependency-free rule over every td
        // crate's committed lock, and it shared the stranded marker above — so
        // its `cargo test` copy was skipping for the same six weeks.
        let root = repo_root();
        require_sibling_locks(&root);
        let roster: Vec<String> = gate_roster().into_iter().map(|k| k.name).collect();
        for (lock, members) in gate_locks() {
            assert!(
                assert_dependency_free(&root, &lock, &members).is_ok(),
                "the committed {lock} must pass its own guard"
            );
            // The derived expectation names only roster crates: never a
            // workspace member, td-net, or a name outside the tree.
            if let LockMembers::Roster { own, allowed } = &members {
                assert_eq!(lock, format!("{own}/Cargo.lock"));
                assert!(roster.contains(own), "{own} is off the roster");
                for dep in allowed {
                    assert!(roster.contains(dep), "{lock} expects off-roster `{dep}`");
                    assert!(
                        !matches!(
                            dep.as_str(),
                            "td-engine" | "td-net" | "td-builder" | "td-recipe"
                        ),
                        "{lock} expects the engine or net tier as a package"
                    );
                }
            }
        }
        assert!(
            assert_dependency_free(&root, "td-review/nope.lock", &own(&[])).is_err(),
            "an unreadable lock reds rather than passing"
        );
    }

    /// td-mta's PostgreSQL client is td-postgres, a sibling: it declares
    /// no external dependency, and none of td-crypto's is admitted to it.
    #[test]
    fn mail_declares_only_sibling_dependencies() {
        let admitted = include_str!("../../td-mta/Cargo.toml");
        let (paths, dev_paths) = manifest_path_dependencies("td-mta", admitted).unwrap();
        assert!(paths.iter().all(|name| name.starts_with("td-")));
        assert_eq!(dev_paths, ["td-calendar"]);
        for expected in [
            "td-db-client",
            "td-db-types",
            "td-mta-schema",
            "td-postgres",
        ] {
            assert!(paths.iter().any(|name| name == expected));
        }
        for line in [
            "tokio-postgres = { version = \"=0.7.18\", default-features = false }",
            crate::crypto_policy::DEPENDENCIES[0],
        ] {
            let manifest =
                admitted.replace("[dependencies]\n", &format!("[dependencies]\n{line}\n"));
            assert_ne!(manifest, admitted);
            assert!(manifest_path_dependencies("td-mta", &manifest).is_err());
        }
    }

    /// td-crypto's backend is td-primitives behind td-tls-provider, both
    /// normal edges; it names no test-only sibling.
    #[test]
    fn crypto_names_its_backend_as_normal_dependencies() {
        let admitted = include_str!("../../td-crypto/Cargo.toml");
        let (paths, dev_paths) = manifest_path_dependencies("td-crypto", admitted).unwrap();
        assert_eq!(paths, ["td-primitives", "td-tls-provider"]);
        assert!(dev_paths.is_empty(), "{dev_paths:?}");
    }

    #[test]
    fn tls_provider_rustls_is_its_own_private_production_pin() {
        let admitted = include_str!("../../td-tls-provider/Cargo.toml");
        let (paths, dev_paths) = manifest_path_dependencies("td-tls-provider", admitted).unwrap();
        assert_eq!(paths, ["td-primitives"]);
        assert!(dev_paths.is_empty());
        for line in crate::crypto_policy::TLS_PROVIDER_DEPENDENCIES {
            assert!(admitted.lines().any(|candidate| candidate == *line));
            // Only this case reaches the grammar: the line is no sibling path
            // for any other crate. The two below change td-tls-provider's
            // manifest, which its hash pin refuses before any line is read.
            let manifest = format!("[package]\nname = \"td-aa\"\n[dependencies]\n{line}\n");
            assert!(manifest_path_dependencies("td-aa", &manifest).is_err());
            let dev = format!(
                "{}\n[dev-dependencies]\n{line}\n",
                admitted.replace(line, "")
            );
            assert!(manifest_path_dependencies("td-tls-provider", &dev).is_err());
            let changed = admitted.replace(line, &line.replace("\"custom-provider\", ", ""));
            assert!(manifest_path_dependencies("td-tls-provider", &changed).is_err());
        }
    }

    /// The manifest grammar admits exactly one spelling of a sibling path
    /// dependency. Every other shape a dependency table can take is refused
    /// with a reason, because a lock cannot distinguish an outside copy under
    /// a roster name from the roster crate itself.
    #[test]
    fn a_manifest_admits_only_the_sibling_path_spelling() {
        let deps = |text: &str| manifest_path_dependencies("td-aa", text);
        assert_eq!(
            deps("[package]\nname = \"td-aa\"\n\n[workspace]\n").unwrap(),
            (Vec::<String>::new(), Vec::<String>::new())
        );
        assert_eq!(
            deps("[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[dev-dependencies]\ntd-cc = { path = \"../td-cc\" } # note\n").unwrap(),
            (vec!["td-bb".to_string()], vec!["td-cc".to_string()])
        );
        assert!(
            deps("[[dependencies]]\ntd-bb = { path = \"../td-bb\" }\n")
                .is_err_and(|e| e.contains("`[[dependencies]]`")),
            "an array-of-tables header is named as one"
        );
        // A crate's `parse_gate_crate` carries both lists; nothing else fills them.
        let parsed = parse_gate_crate("td-aa", "[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[dev-dependencies]\ntd-cc = { path = \"../td-cc\" }\n\n[workspace]\n").unwrap();
        assert_eq!(parsed.path_dependencies, ["td-bb"]);
        assert_eq!(parsed.path_dev_dependencies, ["td-cc"]);
        // Test support is admitted as a dev-dependency and refused as a
        // dependency, where it would link into a shipped binary.
        let harness = "td-test-compositor = { path = \"../td-test-compositor\" }\n";
        assert!(parse_gate_crate("td-aa", &format!("[dev-dependencies]\n{harness}")).is_ok());
        assert!(
            parse_gate_crate("td-aa", &format!("[dependencies]\n{harness}"))
                .is_err_and(|e| e.contains("[dev-dependencies] only"))
        );
        for (bad, why) in [
            ("[dependencies]\ntd-bb = { path = \"../vendor/td-bb\" }\n", "an outside copy under a roster name"),
            ("[dependencies]\ntd-bb = { path = \"../td-bb\", features = [\"x\"] }\n", "a feature list"),
            ("[dependencies]\ntd-bb = \"0.1\"\n", "a registry version"),
            ("[dependencies]\ntd-bb = { git = \"https://example.invalid\" }\n", "a git source"),
            ("[dependencies]\nbb = { package = \"td-bb\", path = \"../td-bb\" }\n", "a rename"),
            ("[dependencies]\ntd-aa = { path = \"../td-aa\" }\n", "a self dependency"),
            ("[dependencies]\ntd-bb = { path = \"../td-bb\" }\ntd-bb = { path = \"../td-bb\" }\n", "a duplicate"),
            ("[dependencies.td-bb]\npath = \"../td-bb\"\n", "the multi-line table form"),
            ("[build-dependencies]\ntd-bb = { path = \"../td-bb\" }\n", "a build dependency"),
            ("[target.'cfg(unix)'.dependencies]\ntd-bb = { path = \"../td-bb\" }\n", "a target-specific table"),
            ("[workspace.dependencies]\ntd-bb = { path = \"../td-bb\" }\n", "a workspace dependency table"),
            ("[\"dependencies\"]\ntd-bb = { path = \"../td-bb\" }\n", "a quoted header"),
            ("[\" dependencies \"]\ntd-bb = { path = \"../td-bb\" }\n", "a quoted header naming another table"),
            ("dependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n[package]\nname = \"td-aa\"\n", "a top-level inline dependency table"),
            ("dependencies.td-bb = { path = \"../vendor/td-bb\" }\n[package]\nname = \"td-aa\"\n", "a top-level dotted dependency key"),
            // Codex's decoy: the outside copy at top level, a roster-named
            // table under a quoted header the folded reading would admit.
            ("dependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n[package]\nname = \"td-aa\"\n[workspace]\n[\" dependencies \"]\ntd-bb = { path = \"../td-bb\" }\n", "a decoy table beside a top-level outside copy"),
            ("[package]\ndescription = \"\"\"\n[dependencies]\n\"\"\"\n", "a multi-line string a line reader cannot see through"),
            // Codex's second decoy: the real edge under a target table, as an
            // inline key this reader would never enter.
            ("[package]\nname = \"td-aa\"\n[target.'cfg(unix)']\ndependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n", "an inline dependency table under a target table"),
            ("[package]\nname = \"td-aa\"\n[target.x86_64-unknown-linux-gnu]\n", "a bare target table"),
            ("[package]\nname = \"td-aa\"\n[target.\"cfg(unix) # x\"]\ndependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n", "a target header hiding behind a comment mark"),
            ("[package]\nname = \"td-aa\"\n[\"dep\\u0065ndencies\"]\ntd-bb = { path = \"../vendor/td-bb\" }\n", "an escaped header spelling the admitted table"),
            ("[package]\nname = \"td-aa\"\n[patch.crates-io]\ntd-bb = { path = \"../vendor/td-bb\" }\n", "a patch table"),
            ("[package]\nname = \"td-aa\"\n[replace]\n\"td-bb:0.1.0\" = { path = \"../vendor/td-bb\" }\n", "a replace table"),
            ("[package]\nname = \"td-aa\"\n[workspace]\ndependencies = { td-bb = { path = \"../vendor/td-bb\" } }\n", "a dependency key under another table"),
            ("[package]\nname = \"td-aa\"\n[workspace]\n\"dependencies\".td-bb = { path = \"../vendor/td-bb\" }\n", "a quoted dotted dependency key under another table"),
            ("[package]\nname = \"td-aa\"\nkeywords = [\n  [1, 2],\n]\n", "a continued array element the gate-table reader refuses too"),
        ] {
            assert!(deps(bad).is_err(), "{why} must red: {bad:?}");
        }
        // The same admitted table with a comment beside its header is fine,
        // whatever the comment quotes; so is a feature or continued value
        // that merely mentions dependencies under another table.
        assert_eq!(
            deps("[package] # don't edit the \"name\"\nname = \"td-aa\"\n[dependencies] # the crate's siblings\ntd-bb = { path = \"../td-bb\" }\n").unwrap(),
            (vec!["td-bb".to_string()], Vec::new())
        );
        assert_eq!(
            deps("[package]\nname = \"td-aa\"\n[features]\nno-dependencies = []\nall = [\n  \"no-dependencies\",\n]\n").unwrap(),
            (Vec::new(), Vec::new())
        );
        // The closure a lock must list follows declared edges transitively,
        // a crate's own dev-dependencies included and a dependency's own
        // dev-dependencies excluded, as cargo resolves them.
        let krate = |name: &str, deps: &[&str], dev: &[&str]| GateCrate {
            trusted_test_root: None,
            native_compositor_tests: false,
            native_fixture_feature: None,
            name: name.to_string(),
            path_dependencies: deps.iter().map(|d| d.to_string()).collect(),
            path_dev_dependencies: dev.iter().map(|d| d.to_string()).collect(),
            clippy_all_targets: false,
            test_args: None,
            gate_test_args: None,
        };
        let roster = [
            krate("td-aa", &["td-bb"], &["td-ee"]),
            krate("td-bb", &["td-cc"], &["td-dd"]),
            krate("td-cc", &[], &[]),
            krate("td-dd", &[], &[]),
            krate("td-ee", &[], &[]),
        ];
        assert_eq!(
            roster_closure(&roster, "td-aa"),
            ["td-bb", "td-cc", "td-ee"]
        );
        assert_eq!(roster_closure(&roster, "td-bb"), ["td-cc", "td-dd"]);
        assert!(roster_closure(&roster, "td-cc").is_empty());
    }

    /// Codex's review case, end to end over a fixture tree: a manifest that
    /// points a roster name at an outside copy is refused by the roster itself,
    /// before any lock is read, and a declared sibling's lock is held to the
    /// closure.
    #[test]
    fn an_outside_copy_under_a_roster_name_is_refused_by_the_roster() {
        let _root_cleanup = crate::test_temp::TempDir::new("td-gate-siblings").unwrap();
        let root = _root_cleanup.join("fixture");
        std::fs::remove_dir_all(&root).ok();
        let write = |rel: &str, text: &str| {
            let p = root.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, text).unwrap();
        };
        write("Cargo.toml", "[workspace]\nmembers = [\"engine\"]\n");
        write("Cargo.lock", "[[package]]\nname = \"td-engine\"\n");
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[workspace]\n");
        write("td-aa/Cargo.lock", "[[package]]\nname = \"td-aa\"\ndependencies = [\n \"td-bb\",\n]\n\n[[package]]\nname = \"td-bb\"\n");
        write(
            "td-bb/Cargo.toml",
            "[package]\nname = \"td-bb\"\n\n[workspace]\n",
        );
        write("td-bb/Cargo.lock", "[[package]]\nname = \"td-bb\"\n");
        let locks = dependency_free_locks(&root).expect("a sibling dependency is admitted");
        for (lock, members) in &locks {
            assert!(
                assert_dependency_free(&root, lock, members).is_ok(),
                "{lock}"
            );
        }
        assert!(locks.iter().any(|(lock, members)| {
            lock == "td-aa/Cargo.lock"
                && *members
                    == LockMembers::Roster {
                        own: "td-aa".into(),
                        allowed: vec!["td-bb".into()],
                    }
        }));
        // The same lock text, from a manifest that reaches an outside copy.
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-bb = { path = \"../vendor/td-bb\" }\n\n[workspace]\n");
        assert!(dependency_free_locks(&root)
            .is_err_and(|e| e.contains("td-aa") && e.contains("../vendor/td-bb")));
        // A declared name that is not on the roster at all.
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-zz = { path = \"../td-zz\" }\n\n[workspace]\n");
        assert!(dependency_free_locks(&root).is_err_and(|e| e.contains("`td-zz`")));
        // Back to the admitted manifest: the two side channels that could
        // redirect an admitted name are refused before any lock is read.
        write("td-aa/Cargo.toml", "[package]\nname = \"td-aa\"\n\n[dependencies]\ntd-bb = { path = \"../td-bb\" }\n\n[workspace]\n");
        assert!(dependency_free_locks(&root).is_ok());
        write(
            ".cargo/config.toml",
            "[target.x86_64-unknown-linux-gnu]\nrunner = [\"x\"]\n",
        );
        assert!(
            dependency_free_locks(&root).is_ok(),
            "the runner config is not a redirect"
        );
        for redirect in [
            "paths = [\"../vendor/td-bb\"]\n",
            "\"paths\" = [\"../vendor/td-bb\"]\n",
            "[paths]\n",
            "[patch.crates-io]\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "[ patch.crates-io ] # spaced\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "[\"patch\".crates-io]\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "[[patch.unused]]\nname = \"td-bb\"\n",
            "[patch.\"crates#io\"]\ntd-bb = { path = \"../vendor/td-bb\" }\n",
            "patch.crates-io.td-bb = { path = \"../vendor/td-bb\" }\n",
            "[source.crates-io]\nreplace-with = \"vendored\"\n",
            "include = [\"overrides.toml\"]\n",
        ] {
            for name in [".cargo/config.toml", ".cargo/config"] {
                write(name, redirect);
                assert!(
                    dependency_free_locks(&root).is_err_and(|e| e.contains("redirects")),
                    "{name} {redirect:?} must red"
                );
                std::fs::remove_file(root.join(name)).unwrap();
            }
        }
        for config in [
            "[env.\"RUSTC_BOOTSTR\\u0041P\"]\nvalue = \"1\"\n",
            "env = { \"RUSTC_BOOTSTR\\u0041P\" = \"1\" }\n",
        ] {
            for file in [".cargo/config.toml", ".cargo/config"] {
                write(file, config);
                assert!(dependency_free_locks(&root).is_err(), "{config:?}");
                std::fs::remove_file(root.join(file)).unwrap();
            }
        }
        // Codex's escape: `"paths"` is `paths` once TOML decodes it.
        write(
            ".cargo/config.toml",
            "\"pa\\u0074hs\" = [\"../vendor/td-bb\"]\n",
        );
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("escape")),
            "an escaped key is refused unread"
        );
        write(
            ".cargo/config.toml",
            "[build]\nrustdocflags = \"\"\"\npaths\n\"\"\"\n",
        );
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("multi-line")),
            "a multi-line string is refused unread"
        );
        // A continued array element that happens to say `paths` is a value.
        write(
            ".cargo/config.toml",
            "[build]\nrustflags = [\n  \"paths\",\n  \"source\",\n]\n",
        );
        assert!(
            dependency_free_locks(&root).is_ok(),
            "array items are not keys"
        );
        std::fs::remove_file(root.join(".cargo/config.toml")).unwrap();
        write("td-aa/.cargo/config.toml", "[build]\n");
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("no .cargo directory")),
            "a crate-local cargo config is refused"
        );
        std::fs::remove_dir_all(root.join("td-aa/.cargo")).unwrap();
        assert!(dependency_free_locks(&root).is_ok());
        // A linked FILE is as stray as a plain one, and a dangling link is
        // nothing; only a linked directory could be rostered, and only under
        // a roster name — a link elsewhere at the root is not looked at.
        write("notes.txt", "");
        write("vendor/keep", "");
        std::os::unix::fs::symlink("notes.txt", root.join("td-notes.txt")).unwrap();
        std::os::unix::fs::symlink("missing", root.join("td-missing")).unwrap();
        std::os::unix::fs::symlink("vendor", root.join("scratch")).unwrap();
        assert!(
            root.join("scratch").is_dir(),
            "the outside link resolves to a directory"
        );
        assert!(
            dependency_free_locks(&root).is_ok(),
            "linked files are skipped"
        );
        // A link whose target cannot be told apart is refused, not skipped.
        std::os::unix::fs::symlink("td-loop", root.join("td-loop")).unwrap();
        assert!(
            dependency_free_locks(&root).is_err_and(|e| e.contains("could not be inspected")),
            "a symlink loop is an error"
        );
        std::fs::remove_file(root.join("td-loop")).unwrap();
        write(
            "vendor/td-cc/Cargo.toml",
            "[package]\nname = \"td-cc\"\n\n[workspace]\n",
        );
        std::os::unix::fs::symlink("vendor/td-cc", root.join("td-cc")).unwrap();
        assert!(
            discover_gate_crates(&root).is_err_and(|e| e.contains("symlink")),
            "a linked td-* directory is refused, not rostered"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// The roster and the command list are one derived set, and this holds the
    /// two halves to each other. It cannot fail while both come from a single
    /// scan — which is the point: it is what reds if a later filter is added to
    /// one and not the other. It caught a real drift when the two WERE
    /// hand-written copies.
    #[test]
    fn every_crate_the_preflight_tests_has_its_lock_guarded() {
        let locks = gate_locks();
        for cmd in gate_cmds() {
            let Some(rest) = cmd.split("--manifest-path ").nth(1) else {
                // `--workspace`: the root lock, which the roster carries.
                assert!(
                    locks.iter().any(|(l, _)| l == "Cargo.lock"),
                    "the workspace lock must be guarded"
                );
                continue;
            };
            let Some(krate) = rest.split('/').next() else {
                continue;
            };
            let lock = format!("{krate}/Cargo.lock");
            assert!(
                locks.iter().any(|(l, _)| *l == lock),
                "{cmd}: {lock} is not in the lock roster"
            );
        }
    }

    /// The REVERSE of the above, and the direction that was missing.
    ///
    /// The check above runs commands → locks, so a crate could be added to the
    /// lock roster with no command and stay silent: its lock is asserted
    /// dependency-free while nothing ever compiles it, which is a crate that
    /// only APPEARS to be checked.
    ///
    /// Both halves are required per crate: `cargo test` alone leaves the
    /// AGENTS.md deny-lints unenforced, since they only fire under the clippy
    /// driver.
    #[test]
    fn every_guarded_lock_has_a_preflight_that_compiles_it() {
        let cmds = gate_cmds();
        for (lock, _) in gate_locks() {
            let krate = match lock.strip_suffix("/Cargo.lock") {
                // The workspace root, which `--workspace` covers.
                None => continue,
                Some(krate) => krate,
            };
            let manifest = format!("--manifest-path {krate}/Cargo.toml");
            for driver in ["cargo test", "cargo clippy"] {
                assert!(
                    cmds.iter()
                        .any(|cmd| cargo_driver(cmd, driver) && cmd.contains(&manifest)),
                    "{krate} is in the lock roster but no `{driver}` in the \
                     command list compiles it — its lints and tests never run \
                     (AGENTS.md, 'Rust code')"
                );
            }
        }
    }

    /// `TARGET_STATIC_RECIPES` is complete, checked the direction that can go
    /// silent.
    ///
    /// The scan it drives runs roster → recipe, so a crate whose recipe stages
    /// Rust sources while the crate is absent from the roster is scanned by
    /// nothing: its `#[path]` includes and its recipe's file list are free to
    /// disagree again, which is the whole failure the scan exists for. So the
    /// recipes are asked rather than the roster believed.
    ///
    /// The question asked of each recipe is whether it STAGES a `.rs` file —
    /// a `"{src}/….rs"` destination — deliberately not whether it names an
    /// `include_str!`. The include is a compile-time read of this repository
    /// and can be spelled over several lines, through `concat!`, or by a
    /// helper; the staged destination is the thing the scan goes on to look
    /// for. A recipe can also stage the heap facade through shared helpers.
    #[test]
    fn every_recipe_that_stages_rust_sources_is_in_the_roster() {
        let root = repo_root();
        let dir = root.join("recipes/src/recipes");
        let mut recipes = Vec::new();
        collect_rs_recursive(&dir, &mut recipes);
        recipes.sort_unstable();
        assert!(!recipes.is_empty(), "no recipes to scan");
        let mut checked = 0usize;
        for path in &recipes {
            let text =
                td_engine::embed_scan::production_code(&std::fs::read_to_string(path).unwrap());
            let rel = repo_relative(&root, path).unwrap();
            let stages_facade = ["td-std/src/lib.rs", "direct_td_std(", "allocation_sources("]
                .iter()
                .any(|marker| text.contains(marker));
            assert_eq!(
                TARGET_STATIC_RECIPES.contains(&("td-std/src", rel.as_str())),
                stages_facade,
                "{rel}: the staged heap facade and its source-scan row must agree"
            );
            let stages_rust = text.lines().any(|line| {
                line.split("\"{src}/").skip(1).any(|rest| {
                    rest.split(DQUOTE as char)
                        .next()
                        .is_some_and(|p| p.ends_with(".rs"))
                })
            });
            if !stages_rust && !stages_facade {
                continue;
            }
            assert!(
                TARGET_STATIC_RECIPES.iter().any(|(_, r)| *r == rel),
                "{rel} stages Rust sources but is not in TARGET_STATIC_RECIPES, \
                 so nothing checks its file list against the crate's #[path] includes"
            );
            checked = checked.saturating_add(1);
        }
        // POSITIVE CONTROL: a scan that matched no recipe would pass whatever
        // the roster said. A recipe that stages a second crate's tree, as
        // td-secret's and td-firstboot's stage td-tpm, has one row per tree.
        let mut distinct: Vec<&str> = TARGET_STATIC_RECIPES.iter().map(|(_, r)| *r).collect();
        distinct.sort_unstable();
        distinct.dedup();
        assert_eq!(
            checked,
            distinct.len(),
            "the roster and the recipes that stage Rust sources are different sizes"
        );
    }

    #[test]
    fn heap_facade_edits_reach_the_mounted_helpers_and_recipe_checks() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        let output = path_output(&root, "td-std/src/lib.rs");
        for dependent in ["td-audio", "td-authd", "td-jail", "td-sh"] {
            assert!(
                output.contains(&format!("--manifest-path {dependent}/Cargo.toml")),
                "{output}"
            );
        }
        assert!(
            output.contains("recipe-checks scope: td-std/src/lib.rs "),
            "{output}"
        );
    }

    #[test]
    fn engine_date_source_selects_its_indirect_cargo_readers() {
        let root = repo_root();
        if !root.join("td-calendar/Cargo.toml").is_file() {
            return;
        }
        let path = "td-calendar/src/gregorian.rs";
        let commands = cargo_test_cmds(&root, &[path.to_string()]).unwrap();
        for name in ["td-boot", "td-secret", "td-update"] {
            assert!(
                commands
                    .iter()
                    .any(|cmd| cmd_manifest_crate(cmd) == Some(name)),
                "{name}"
            );
        }
    }

    /// `every_builder_embed_is_fingerprinted` holds the list to the code.
    #[test]
    fn a_source_the_engine_includes_selects_the_engine_check() {
        let root = repo_root();
        if discover_gate_crates(&root).is_err() {
            eprintln!("SKIP: no roster crates (builder-only sandbox)");
            return;
        }
        for path in crate::engine_set::INCLUDED {
            if path.ends_with(".rs") {
                let targets = compute_selection(&root, &[path.to_string()]).targets;
                assert!(
                    targets.iter().any(|target| target == "check-engine"),
                    "{path}: {targets:?}"
                );
            }
        }
    }

    #[test]
    fn net_preflight_follows_its_heap_dependencies() {
        let root = repo_root();
        for (path, required) in [
            ("td-alloc/src/raw.rs", true),
            ("td-std/src/lib.rs", true),
            ("td-alloc/Cargo.toml", true),
            ("td-std/Cargo.toml", true),
            ("td-alloc/Cargo.lock", false),
            ("td-alloc/examples/no_std.rs", false),
            ("td-alloc/tests/budgets.rs", false),
            ("td-std/Cargo.lock", false),
            ("td-alloc-std/src/hash_map.rs", false),
        ] {
            let output = path_output(&root, path);
            let goals = output
                .lines()
                .find_map(|line| line.trim().strip_prefix("td-builder check "))
                .unwrap();
            assert!(
                goals
                    .split_ascii_whitespace()
                    .any(|goal| goal == "recipe-checks"),
                "{path}: {output}"
            );
            assert_eq!(
                output.contains("gate-crates net-test"),
                required,
                "{path}: {output}"
            );
        }
        let outside = path_output(&root, "td-alloc/src/../../unmapped.txt");
        assert!(!outside.contains("gate-crates net-test"), "{outside}");
    }

    // DURABLE renderer guard (replaces the now-deleted shell differential — the
    // shell oracle was the removable migration leg, retired with the cutover,
    // directive 4). Asserts the FULL `--path` render byte-for-byte for paths whose
    // mapping is INDEPENDENT of repo files.
    //
    // It no longer runs with NO repo tree: one line of each expectation is the
    // cargo-test render, which is derived from the sibling `td-*` crates rather
    // than read from a constant. In the builder-only package sandbox it SKIPS,
    // the way the reader-graph tests do. Pinning the crate list here instead
    // would rebuild the central table this mechanism removed.
    // The dynamic mappings stay covered by `self_test_passes_against_repo`.
    #[test]
    fn renders_exact_output_for_static_paths() {
        let root = repo_root();
        // The unnarrowed cargo line, derived for the same reason as above: the
        // rest of each expectation below stays pinned byte-for-byte, which is
        // what these tests are for.
        let Ok(cmds) = super::cargo_test_cmds_all(&allocation::Alloc::UNLIMITED, &root) else {
            eprintln!("SKIP: no sibling td-* crates (builder-only sandbox)");
            return;
        };
        let full_cargo = render_cargo_test(&cmds);
        // What a selection that runs the gates without the integration tier
        // says it leaves to main.
        let deferred = format!("  {}", crate::integration::deferred_note());
        // What a selection that runs the recipe gate says it leaves to main.
        let defers = "  recipe-checks defers to main each check whose key differs from a pass here only in the builder engine or evaluator (TD_CHECK_DEFER_ENGINE on the command above)";
        let expect = |lines: &[&str]| -> String {
            let mut s = lines.join("\n");
            s.push('\n');
            s
        };

        // builder/src/* → check-engine smoke + the engine note (waived).
        assert_eq!(
            path_output(&root, "builder/src/main.rs"),
            expect(&[
                "affected-checks: explicit path mode",
                "",
                "Changed paths:",
                "  builder/src/main.rs",
                "",
                "Selected checks:",
                // No crate leg observes main.rs: the workspace legs alone.
                "  rustfmt --check (every Rust file) + cargo test + clippy --frozen --workspace (builder/recipes/engine)",
                "  td-builder check check-engine check",
                defers,
                &deferred,
                "",
                "Waiver: inspection only (--path does not prove the branch diff)",
                "Branch-mode policy for these paths: the full check would be waived",
                "",
                "Notes:",
                "  - builder/src/main.rs is the td-builder build engine: the ~2-min check-engine smoke (compile + unit tests) is the fast signal; the from-source build coverage is the full check (DESIGN §7.2).",
                "",
                "Dry run only. Re-run with --run to execute.",
            ])
        );

        // Loop spine → the whole behavioral tier + engine tests (waived).
        assert_eq!(
            path_output(&root, "check.sh"),
            expect(&[
                "affected-checks: explicit path mode",
                "",
                "Changed paths:",
                "  check.sh",
                "",
                "Selected checks:",
                "  for f in start build-vm build-iso build-server-image test-iso publish host-preflight.sh install-fonts install-apps tests/*.sh ci/*.sh; do sh -n \"$f\" || exit 1; done",
                &full_cargo,
                "  td-builder check check",
                defers,
                &deferred,
                "",
                "Waiver: inspection only (--path does not prove the branch diff)",
                "Branch-mode policy for these paths: the full check would be waived",
                "",
                "Notes:",
                "  - check.sh touches the loop spine: validated by the full check (the runner runs itself over every gate).",
                "",
                "Dry run only. Re-run with --run to execute.",
            ])
        );

        // td-review → the cargo-test preflight over the workspace suite and
        // td-review's OWN manifest, and recipe-checks scoped to its recipe
        // and realized-output check. Pinned as exact output because the
        // absences are the point — a stray manifest would run another
        // crate's suite, and an unscoped recipe-checks every recipe's, for a
        // crate none of them reads.
        assert_eq!(
            path_output(&root, "td-review/src/land.rs"),
            expect(&[
                "affected-checks: explicit path mode",
                "",
                "Changed paths:",
                "  td-review/src/land.rs",
                "",
                "Selected checks:",
                "  rustfmt --check (every Rust file) + cargo test + clippy --frozen --workspace (builder/recipes/engine) + --manifest-path td-review/Cargo.toml -- --include-ignored [also --bins]",
                "  td-builder check check recipe-checks",
                "  recipe-checks scope: td-review/src/land.rs (TD_CHECK_SCOPE on the command above)",
                defers,
                &deferred,
                "",
                "Waiver: inspection only (--path does not prove the branch diff)",
                "Branch-mode policy for these paths: the full check would be waived",
                "",
                "Dry run only. Re-run with --run to execute.",
            ])
        );

        // Docs → no checks (waived).
        assert_eq!(
            path_output(&root, "README.md"),
            expect(&[
                "affected-checks: explicit path mode",
                "",
                "Changed paths:",
                "  README.md",
                "",
                "Selected checks: none (docs-only or ignored local metadata)",
                "",
                "Waiver: inspection only (--path does not prove the branch diff)",
                "Branch-mode policy for these paths: the full check would be waived",
                "",
                "Dry run only. Re-run with --run to execute.",
            ])
        );

        // Catch-all → the whole behavioral tier (waived).
        assert_eq!(
            path_output(&root, "totally/unmapped/path.xyz"),
            expect(&[
                "affected-checks: explicit path mode",
                "",
                "Changed paths:",
                "  totally/unmapped/path.xyz",
                "",
                "Selected checks:",
                "  td-builder check check",
                defers,
                &deferred,
                "",
                "Waiver: inspection only (--path does not prove the branch diff)",
                "Branch-mode policy for these paths: the full check would be waived",
                "",
                "Notes:",
                "  - No mapping for totally/unmapped/path.xyz — running the full check. Update builder/src/affected.rs with a mapping for it.",
                "",
                "Dry run only. Re-run with --run to execute.",
            ])
        );
    }
}
