use crate::shared::BUILD_ROOT_PATH;
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

const PROGRAM: &str = "td-tls-peers";
const OPENSSL: &str = "test-peer-openssl";

/// td-tls against Debian's own OpenSSL, each as client and as server, over Unix
/// sockets (TRUST.md, "Debian test peers"). The build root has its libraries.
pub fn recipe() -> Recipe {
    Recipe::mesboot("td-tls-test", "1.0")
        .native_inputs(&[PROGRAM])
        .inputs(&[OPENSSL])
        .build_root()
        .steps(vec![
            Step::run(
                "{root}",
                &[
                    "/usr/bin/dpkg-deb",
                    "--extract",
                    "{in:test-peer-openssl}",
                    "{root}/peer",
                ],
            )
            .env("PATH", BUILD_ROOT_PATH),
            Step::MkDir {
                path: "{root}/run".into(),
            },
            // There, as a socket's path is a short one.
            Step::run(
                "{root}/run",
                &[
                    "{in:td-tls-peers}/bin/td-tls-peers",
                    "{root}/peer/usr/bin/openssl",
                    ".",
                ],
            ),
            Step::MkDir {
                path: "{out}".into(),
            },
            Step::WriteFile {
                path: "{out}/result".into(),
                content:
                    "PASS: td-tls and OpenSSL agree in every row, each as client and as server\n"
                        .into(),
                exec: false,
            },
        ])
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check td-tls-test: td-tls against Debian's OpenSSL, as client and as server"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-tls-test 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TRUST.md: a test peer is an input of its test alone, and neither that
    /// test nor its program is an input of anything, so no output is made with
    /// a peer and no image can hold one.
    #[test]
    fn only_this_check_reads_the_peers() {
        for pin in crate::source_pins::all() {
            let peer = pin.key.starts_with("test-peer-");
            assert!(!peer || pin.key == OPENSSL, "{} has no test", pin.key);
        }
        for (stem, recipe) in crate::catalog::all() {
            let text = recipe.to_json().to_canonical();
            for (name, readers) in [
                (OPENSSL, &["td-tls-test"][..]),
                (PROGRAM, &["td-tls-peers", "td-tls-test"]),
                ("td-tls-test", &["td-tls-test"]),
            ] {
                let named = text.contains(&format!("\"{name}\""));
                assert_eq!(named, readers.contains(&stem), "{stem}: {name}");
            }
        }
    }
}
