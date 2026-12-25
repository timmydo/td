use crate::shared::BUILD_ROOT_PATH;
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

const PROGRAM: &str = "td-tls-peers";
const SUITE: &str = "boringssl-suite-source";
/// Go and the libraries the suite's runner takes from outside, by their Debian
/// packages.
const GO: &[&str] = &[
    "test-peer-golang-1.27-go",
    "test-peer-golang-1.27-src",
    "test-peer-golang-golang-x-crypto-dev",
    "test-peer-golang-golang-x-sys-dev",
    "test-peer-golang-golang-x-term-dev",
    "test-peer-golang-golang-x-text-dev",
];
const MODULE: &str = "boringssl.googlesource.com/boringssl.git";

/// BoringSSL's own test suite against td-tls (TRUST.md, "Debian test peers").
/// The recipe compiles the suite's runner, a Go program, with Debian's Go. A
/// build has no loopback, so the check's runner then starts it on the check
/// sandbox's (checks/tls_suite.rs), with `td-tls-peers` as the shim it drives.
pub fn recipe() -> Recipe {
    let package = format!("{MODULE}/ssl/test/runner");
    let source = format!("{{root}}/path/src/{MODULE}");
    let mut steps: Vec<Step> = GO
        .iter()
        .map(|package| {
            Step::run(
                "{root}",
                &[
                    "/usr/bin/dpkg-deb",
                    "--extract",
                    &format!("{{in:{package}}}"),
                    "{root}/go",
                ],
            )
            .env("PATH", BUILD_ROOT_PATH)
        })
        .collect();
    steps.extend([
        Step::MkDir {
            path: source.clone(),
        },
        Step::MkDir {
            path: "{root}/home".into(),
        },
        // Two directories are all of BoringSSL that is unpacked: none of its C
        // or C++ is here.
        Step::run(
            "{root}",
            &[
                "/usr/bin/tar",
                "-xzf",
                &format!("{{in:{SUITE}}}"),
                "-C",
                &source,
                "--strip-components=1",
                "--wildcards",
                "boringssl-*/ssl/test/runner",
                "boringssl-*/util/testresult",
            ],
        )
        .env("PATH", BUILD_ROOT_PATH),
        // Without modules Go looks for its libraries in GOPATH alone, where
        // Debian's packages put them, and downloads nothing.
        Step::run(
            "{root}",
            &[
                "{root}/go/usr/lib/go-1.27/bin/go",
                "test",
                "-c",
                "-trimpath",
                "-o",
                "{out}/bin/runner",
                &package,
            ],
        )
        .env("PATH", BUILD_ROOT_PATH)
        .env("HOME", "{root}/home")
        .env("GOROOT", "{root}/go/usr/lib/go-1.27")
        .env("GOPATH", "{root}/path:{root}/go/usr/share/gocode")
        .env("GOCACHE", "{root}/cache")
        .env("GO111MODULE", "off")
        .env("GOPROXY", "off")
        .env("GOTOOLCHAIN", "local")
        .env("GOENV", "off")
        .env("GOTELEMETRY", "off")
        .env("CGO_ENABLED", "0"),
        Step::Require {
            paths: vec!["{out}/bin/runner".into()],
            exec: true,
        },
    ]);
    let mut inputs = vec![SUITE];
    inputs.extend(GO);
    Recipe::mesboot("td-tls-suite", "1.0")
        .native_inputs(&[PROGRAM])
        .inputs(&inputs)
        .build_root()
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check td-tls-suite: BoringSSL's test suite against td-tls, over the check's loopback"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-tls-suite 1
"#,
        )
        .with_runner(CheckRunner::TlsSuite)])
}
