use crate::shared::{BUILD_ROOT_PATH as PATH, BUILD_ROOT_SH as SH};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

// td-sh-test: build-shape validation of the target-built shell.
//
// This asserts — per repo policy that recipes test their output — that the
// shipped td-sh binary is the self-contained STATIC ELF the boot-critical
// `/bin/sh` slot requires (`/bin/sh` runs in stage-1 init before the dynamic
// uutils glibc closure is reachable). It re-proves, with an independent readelf
// walk, what the producer's `assert_static` fail-closes on:
//   1. td-sh is an ELF64 x86-64 *executable* (readelf: class ELF64, machine
//      x86-64, type EXEC) — EXEC (not DYN) is the non-PIE static shape,
//   2. it carries NO PT_INTERP program header — nothing asks a dynamic loader to
//      map it, so it can run before the dynamic loader/closure is present,
//   3. it has NO dynamic NEEDED entry (a fully static link has no dynamic
//      section at all) — an EMPTY runtime closure, no libc.so to resolve.
// It then runs the binary with a numbered redirection and a nested td-sh so a mis-built ELF with correct
// headers but a broken entry point / static link fails here, not just a shape
// mismatch.
//
// This is a BUILD-shape + smoke-exec check, not a conformance one. td-sh's actual
// POSIX behavior is driven by the host-side conformance harness in the td-sh crate
// (tests/conformance.rs over the Oils spec corpus), which runs green in the shared
// per-change cargo-test gate. The shape build + smoke-exec here proves the SEPARATE
// property that harness cannot: that the target toolchain links td-sh into the
// self-contained static ELF the boot-critical `/bin/sh` slot requires.
//
// The walk runs in the Debian build root under its GNU bash, never td-sh: a
// shell that mis-read a pipeline's status could pass its own check. Its
// readelf and grep are the root's too, with PATH the root's /usr/bin alone,
// and test subjects run by store path or explicit links to those paths.
pub fn recipe() -> Recipe {
    let bin = "{in:td-sh}/bin/td-sh";
    let readelf = "/usr/bin/readelf";
    let mut steps = Vec::new();

    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-c",
                &format!(
                    "h=$('{readelf}' -h '{bin}' 2>/dev/null) || {{ echo 'readelf -h failed on td-sh' >&2; exit 1; }}; \
                     printf '%s\\n' \"$h\" | grep -i 'class:'   | grep -qi 'ELF64'  || {{ echo 'td-sh is not ELF64' >&2; exit 1; }}; \
                     printf '%s\\n' \"$h\" | grep -i 'machine:' | grep -qi 'x86-64' || {{ echo 'td-sh is not x86-64' >&2; exit 1; }}; \
                     printf '%s\\n' \"$h\" | grep -qE 'Type:[[:space:]]+EXEC([[:space:]]|$)' || {{ echo 'td-sh is not a static ET_EXEC — a DYN/PIE (Type: DYN, whose parenthetical also says Executable) would need runtime relocation' >&2; exit 1; }}; \
                     lout=$('{readelf}' -l '{bin}' 2>/dev/null) || {{ echo 'readelf -l failed on td-sh (cannot verify absence of PT_INTERP)' >&2; exit 1; }}; \
                     if printf '%s\\n' \"$lout\" | grep -qi 'INTERP'; then echo 'td-sh carries a PT_INTERP program header — it is not static' >&2; exit 1; fi; \
                     dout=$('{readelf}' -d '{bin}' 2>/dev/null) || {{ echo 'readelf -d failed on td-sh (cannot verify absence of dynamic NEEDED)' >&2; exit 1; }}; \
                     if printf '%s\\n' \"$dout\" | grep -qi 'NEEDED'; then echo 'td-sh has a dynamic NEEDED entry — its runtime closure is not empty' >&2; exit 1; fi"
                ),
            ],
        )
        .env("PATH", PATH),
    );
    // Exercise inheritance with the very same static shell as the child.
    steps.push(
        Step::run(
            "{root}",
            &[
                bin,
                "-ec",
                r#"exec 9>/dev/null
                   "$1" -c 'echo inherited >&9'
                   before=$(ulimit -Hn)
                   if (ulimit -n 32); then exit 1; fi
                   limit=$("$1" -ec 'ulimit -n 32; exec "$1" -c "ulimit -Hn"' sh "$1")
                   test "$limit" = 32
                   test "$(ulimit -Hn)" = "$before""#,
                "sh",
                bin,
            ],
        )
        .env("PATH", PATH),
    );

    // Exercise both installer paths offline. The root's tools create the
    // inputs and verify what the target shell and applets produced.
    for (name, target) in [
        ("bash", bin),
        ("sha256sum", "{in:td-util}/bin/td-util"),
        ("sha512sum", "{in:td-util}/bin/td-util"),
        ("tar", "{in:td-util}/bin/td-util"),
    ] {
        steps.push(Step::Symlink {
            target: target.into(),
            link: format!("{{root}}/{name}"),
        });
    }
    steps.push(
        Step::run(
            "{root}",
            &[
                SH,
                "-ec",
                r#"printf abc > antigravity
                   printf skip > extra
                   mkdir staging
                   tar -czf payload.tar.gz extra antigravity
                   export expected=$(sha512sum payload.tar.gz | cut -d' ' -f1)
                   ./bash <<'AGY'
set -euo pipefail
actual=$(./sha512sum payload.tar.gz | cut -d' ' -f1 || true)
[ -n "$actual" ] && [ "$actual" = "$expected" ] || exit 1
./tar -xzf payload.tar.gz -C staging antigravity
AGY
                   test "$(cat staging/antigravity)" = abc
                   test ! -e staging/extra
                   ./bash <<'CLAUDE'
set -e
platform=linux-x64
json='{"linux-x64":{"checksum":"ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad","size":3}}'
checksum() {
    [[ $json =~ \"$platform\"[[:space:]]*:[[:space:]]*[{][^{}]*\"checksum\"[[:space:]]*:[[:space:]]*\"([a-f0-9]{64})\" ]] || return 1
    echo "${BASH_REMATCH[1]}"
}
expected_hash=$(checksum)
actual=$(./sha256sum antigravity | cut -d' ' -f1)
[ "$expected_hash" = "$actual" ]
[[ $json =~ \"size\"[[:space:]]*:[[:space:]]*([0-9]+) ]]
echo "${BASH_REMATCH[1]}" > size
CLAUDE
                   test "$(cat size)" = 3"#,
            ],
        )
        .env("PATH", PATH),
    );

    steps.push(Step::MkDir {
        path: "{out}".into(),
    });
    steps.push(Step::WriteFile {
        path: "{out}/result".into(),
        content: "PASS: td-sh is a statically-linked ELF64 x86-64 executable (ET_EXEC) with no PT_INTERP and no dynamic NEEDED entry, and passes an open fd 9 to a second copy of itself — a self-contained /bin/sh with an empty runtime closure, runnable in stage-1 init before the dynamic loader/closure is present\n".into(),
        exec: false,
    });
    steps.push(Step::Require {
        paths: vec!["{out}/result".into()],
        exec: false,
    });

    Recipe::mesboot("td-sh-test", "1.0")
        .build_root()
        .native_inputs(&["td-sh", "td-util"])
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check td-sh-test: build-plan --auto builds td-sh (the target /bin/sh, statically linked by the /td/store target Rust toolchain through td-link against td glibc), asserts a self-contained static ELF64 x86-64 executable (ET_EXEC, no PT_INTERP, no dynamic NEEDED), and runs a nested shell with fd 9 inherited"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-sh-test 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    /// td-sh is graded only by the Debian build root's bash and tools, never
    /// by its own: the root's bash is the independent shell.
    #[test]
    fn td_sh_is_graded_only_by_the_roots_bash_and_tools() {
        crate::shared::assert_build_root_test(
            &super::recipe(),
            &["td-sh", "td-util"],
            &["td-sh", "td-util"],
        );
    }
}
