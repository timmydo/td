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
                    "openssl",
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

    /// TRUST.md: a test peer is an input of its test alone, as BoringSSL's suite
    /// is, and neither the tests nor their program is an input of anything else,
    /// so no other output is made with a peer and no image can hold one.
    #[test]
    fn only_this_check_reads_the_peers() {
        const SUITE: &str = "td-tls-suite";
        let pins = crate::source_pins::all();
        let peers = pins.iter().map(|pin| &pin.key[..]).filter_map(|key| {
            let reader = match key {
                OPENSSL => "td-tls-test",
                "boringssl-suite-source" => SUITE,
                _ if key.starts_with("test-peer-golang-") => SUITE,
                _ if key.starts_with("test-peer-") => panic!("{key} has no test"),
                _ => return None,
            };
            Some((key, vec![reader]))
        });
        let mut names: Vec<(&str, Vec<&str>)> = peers.collect();
        assert_eq!(names.len(), 8);
        names.push((PROGRAM, vec![PROGRAM, SUITE, "td-tls-test"]));
        names.push(("td-tls-test", vec!["td-tls-test"]));
        names.push((SUITE, vec![SUITE]));
        for (stem, recipe) in crate::catalog::all() {
            let text = recipe.to_json().to_canonical();
            for (name, readers) in &names {
                let named = text.contains(&format!("\"{name}\""));
                assert_eq!(named, readers.contains(&stem), "{stem}: {name}");
            }
        }
    }
}
