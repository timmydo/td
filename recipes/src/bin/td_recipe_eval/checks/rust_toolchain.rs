use std::path::Path;

use td_recipe::catalog;
use td_recipe::types::CheckRunner;

use crate::check_runner::{is_executable, RecipeCheckRunner, TD_STORE_DIR};

// The nested `stage/td/store/<pkg>` prefix the glibc recipe output carries.
// `td-builder`'s toolchain_x86_64::GLIBC_X86_64_STAGE embeds the same pinned
// version; the two must move together on a libc bump (re #547).
pub(super) const GLIBC_STAGE: &str = "stage/td/store/glibc-2.41-x86_64";

/// The userland the proof runs, each with its binary, in the order
/// `CheckRunner::RustToolchain` declares them.
const PROVED_USERLAND: &[(&str, &str)] =
    &[("ripgrep", "rg"), ("fd", "fd"), ("uutils", "coreutils")];

/// The proof script's own tools, declared after `PROVED_USERLAND`: td-sh
/// runs it, td-util serves `mkdir` and `uname` and td-txt `grep`, each a static
/// multicall at `bin/<stem>`. None of them is a program the proof grades.
const SCRIPT_USERLAND: &[&str] = &["td-sh", "td-util", "td-txt"];

// The toolchain's ELF shape, its rustc/Cargo/Clippy smokes and the shipped
// userland's ELF and debug companions are rust-toolchain-test's, graded in
// the Debian build root. This check keeps what needs the control plane: the
// toolchain, and the userland it built, run in a host-free /td/store
// namespace.
pub(crate) fn run(runner: &RecipeCheckRunner) -> Result<(), String> {
    ensure_declared(CheckRunner::RustToolchain.extra_builds())?;
    runner.prepare_recipe_target("rust-toolchain")?;
    let build_out = runner.build_plan("rust-toolchain")?;
    let rust_tree = runner.ladder_out_from(&build_out, "rust-toolchain")?;
    println!(
        "   [toolchain] x86_64 upstream Rust 1.101.0 via build-plan --auto, retargeted onto td glibc/libgcc/zlib ({})",
        rust_tree.display()
    );
    let rust_path = format!("{TD_STORE_DIR}/{}", path_basename(&rust_tree)?);
    for (binary, version) in [("rustc", "rustc 1.101.0"), ("cargo", "cargo 1.101.0")] {
        let out =
            runner.store_ns_output(&[&format!("{rust_path}/bin/{binary}"), "--version"], None)?;
        if !out.starts_with(version) {
            return Err(format!(
                "{binary} version did not match the pinned 1.101.0 release: {}",
                out.trim()
            ));
        }
    }

    let packages = PROVED_USERLAND
        .iter()
        .map(|(stem, binary)| built(runner, stem, binary))
        .collect::<Result<Vec<_>, _>>()?;
    let tools = SCRIPT_USERLAND
        .iter()
        .map(|stem| Ok(format!("{}/bin/{stem}", built(runner, stem, stem)?)))
        .collect::<Result<Vec<_>, String>>()?;
    prove_userland(runner, &packages, &tools)?;
    println!(
        "PASS: rust-toolchain: upstream Rust 1.101.0 rustc and Cargo, and the ripgrep, fd and uutils it built, run on td glibc under own-root /td/store with /gnu/store absent"
    );
    Ok(())
}

/// `stem` built by its plan into the check's store, which the proof's
/// namespace binds: its tree's path there, holding `bin/<binary>`.
fn built(runner: &RecipeCheckRunner, stem: &str, binary: &str) -> Result<String, String> {
    runner.prepare_recipe_target(stem)?;
    let out = runner.build_plan(stem)?;
    let tree = runner.ladder_out_from(&out, stem)?;
    let program = tree.join("bin").join(binary);
    if !is_executable(&program) {
        return Err(format!(
            "{stem}: bin/{binary} is not an executable in the check's store ({})",
            program.display()
        ));
    }
    Ok(format!("{TD_STORE_DIR}/{}", path_basename(&tree)?))
}

/// The runner's declared builds must be `PROVED_USERLAND` then
/// `SCRIPT_USERLAND`, so the key and reach that read them name exactly what
/// is built here.
fn ensure_declared(declared: &[&str]) -> Result<(), String> {
    let proved = PROVED_USERLAND.iter().map(|(stem, _)| stem);
    if proved.clone().chain(SCRIPT_USERLAND).eq(declared) {
        return Ok(());
    }
    Err(format!(
        "rust-toolchain declares the builds [{}] but its product proof exercises \
         [{}] under [{}]; change both together",
        declared.join(" "),
        proved.copied().collect::<Vec<_>>().join(" "),
        SCRIPT_USERLAND.join(" ")
    ))
}

fn prove_userland(
    runner: &RecipeCheckRunner,
    packages: &[String],
    tools: &[String],
) -> Result<(), String> {
    let ([rg, fd, uutils], [sh, util, txt]) = (packages, tools) else {
        return Err(format!(
            "the product proof got {} packages and {} tools",
            packages.len(),
            tools.len()
        ));
    };
    // Their versions come from the recipes, so a bump needs no edit to
    // this proof.
    let version = |stem: &str| {
        catalog::lookup(stem)
            .map(|r| r.version)
            .ok_or_else(|| format!("no recipe `{stem}' for the product proof"))
    };
    let (rg_version, fd_version, uutils_version) =
        (version("ripgrep")?, version("fd")?, version("uutils")?);
    // td-sh runs it with no PATH to search: every program is named by its
    // store path, the multicalls by their applet argument. One build of
    // each product may be visible, the plan's, so its companion and
    // assembly-exception marker and its freedom from /gnu/store are checked
    // on the very files that run; rust-toolchain-test grades their ELF.
    let script = format!(
        "set -eu\n\
         test ! -e /gnu/store\n\
         PATH=/nonexistent\n\
         export PATH\n\
         util='{util}'\n\
         txt='{txt}'\n\
         rg='{rg}/bin/rg'\n\
         fd='{fd}/bin/fd'\n\
         uutils='{uutils}/bin/coreutils'\n\
         for p in {TD_STORE_DIR}/*-ripgrep-{rg_version}; do test \"$p\" = '{rg}' || exit 89; done\n\
         for p in {TD_STORE_DIR}/*-fd-{fd_version}; do test \"$p\" = '{fd}' || exit 89; done\n\
         for p in {TD_STORE_DIR}/*-uutils-{uutils_version}; do test \"$p\" = '{uutils}' || exit 89; done\n\
         for b in \"$rg\" \"$fd\" \"$uutils\"; do\n\
           package=${{b%/bin/*}}\n\
           test -f \"$package/lib/debug/bin/${{b##*/}}.debug\" || exit 93\n\
           for line in exception.0.source=glibc-x86-64 exception.1.source=gcc-runtime exception.2.source=rust-toolchain; do\n\
             \"$txt\" grep -F -x \"$line\" \"$package/lib/debug/.td-assembly-exception\" >/dev/null || exit 94\n\
           done\n\
           rc=0; \"$txt\" grep -a -F -q /gnu/store \"$b\" || rc=$?; [ \"$rc\" = 1 ] || exit 90\n\
         done\n\
         \"$util\" mkdir -p /tmp/td-userland/sub\n\
         printf '%s\\n' TD-414-NEEDLE >/tmp/td-userland/sub/known-needle.txt\n\
         rg_out=$(\"$rg\" --fixed-strings TD-414-NEEDLE /tmp/td-userland)\n\
         case \"$rg_out\" in *TD-414-NEEDLE*) ;; *) exit 91 ;; esac\n\
         fd_out=$(\"$fd\" '^known-needle[.]txt$' /tmp/td-userland)\n\
         case \"$fd_out\" in */known-needle.txt) ;; *) exit 92 ;; esac\n\
         uu_out=$(\"$uutils\" printf '%s:%s\\n' TD UUTILS)\n\
         test \"$uu_out\" = TD:UUTILS || exit 95\n\
         test \"$(\"$uutils\" cat /tmp/td-userland/sub/known-needle.txt)\" = TD-414-NEEDLE || exit 96\n\
         test \"$(\"$util\" uname -s)\" = Linux || exit 97\n\
         rc=0; \"$uutils\" timeout 0.1 \"$uutils\" sleep 5 || rc=$?\n\
         test \"$rc\" = 124 || exit 98\n\
         lines=$(\"$uutils\" yes striped | \"$uutils\" head -n 2)\n\
         test \"$lines\" = \"$(printf '%s\\n' striped striped)\" || exit 98\n\
         uu_id=$(\"$uutils\" id -u)\n\
         case \"$uu_id\" in ''|*[!0-9]*) exit 98 ;; esac\n\
         \"$uutils\" --list >/tmp/td-userland/uutils-list || exit 99\n\
         rc=0; \"$txt\" grep -F -x stdbuf /tmp/td-userland/uutils-list >/dev/null || rc=$?; [ \"$rc\" = 1 ] || exit 100\n\
         rc=0; \"$txt\" grep -F -x uname /tmp/td-userland/uutils-list >/dev/null || rc=$?; [ \"$rc\" = 1 ] || exit 101\n\
         rc=0; \"$txt\" grep -F -x true /tmp/td-userland/uutils-list >/dev/null || rc=$?; [ \"$rc\" = 1 ] || exit 102\n\
         rc=0; \"$txt\" grep -F -x false /tmp/td-userland/uutils-list >/dev/null || rc=$?; [ \"$rc\" = 1 ] || exit 103\n\
         printf '%s\\n' TD-USERLAND-OK\n"
    );
    let out = runner
        .store_ns_output(&[sh, "-c", &script], None)
        .map_err(|e| format!("ripgrep/fd/uutils product proof: {e}"))?;
    if !out.lines().any(|line| line == "TD-USERLAND-OK") {
        return Err(format!(
            "ripgrep/fd/uutils product proof emitted no success marker: {}",
            out.trim()
        ));
    }
    println!(
        "   [product] ripgrep {rg_version}, fd {fd_version} and uutils {uutils_version}, built with upstream Rust, all ran under own-root /td/store"
    );
    Ok(())
}

pub(super) fn path_basename(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| !name.is_empty())
        .ok_or_else(|| format!("path has no UTF-8 basename: {}", path.display()))
}

#[cfg(test)]
mod tests {
    /// The proof exercises exactly the builds the runner declares, so the
    /// verdict key reads what the proof builds and nothing is built unproved.
    #[test]
    fn the_proof_exercises_exactly_the_declared_builds() {
        let declared = td_recipe::types::CheckRunner::RustToolchain.extra_builds();
        super::ensure_declared(declared).unwrap();
        // A drift either way is refused, not built.
        for drifted in [
            &["ripgrep", "fd", "uutils"][..],
            &["ripgrep", "fd", "uutils", "td-sh", "td-txt", "td-util"],
            &[
                "ripgrep", "fd", "uutils", "td-sh", "td-util", "td-txt", "gawk",
            ],
        ] {
            let refused = super::ensure_declared(drifted).unwrap_err();
            assert!(refused.contains("change both together"), "{refused}");
        }
        // No ladder rung serves the proof any more.
        for stem in declared {
            assert!(
                !stem.contains("mesboot") && !stem.ends_with("-self"),
                "{stem}"
            );
        }
    }
}
