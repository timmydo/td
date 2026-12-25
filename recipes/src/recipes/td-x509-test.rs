use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

const PROGRAM: &str = "td-x509-limbo";
const CORPUS: &str = "x509-limbo-source";

/// td-x509 over x509-limbo's 9,810 certificate paths, each judged as the
/// corpus asks or as td-x509-limbo's list of exceptions says and why.
pub fn recipe() -> Recipe {
    Recipe::mesboot("td-x509-test", "1.0")
        .native_inputs(&[PROGRAM])
        .inputs(&[CORPUS])
        .steps(vec![
            Step::run(
                "{root}",
                &[
                    "{in:td-x509-limbo}/bin/td-x509-limbo",
                    "{in:x509-limbo-source}",
                ],
            ),
            Step::MkDir {
                path: "{out}".into(),
            },
            Step::WriteFile {
                path: "{out}/result".into(),
                content: "PASS: td-x509 judges every x509-limbo case as expected\n".into(),
                exec: false,
            },
        ])
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check td-x509-test: judge x509-limbo's certificate paths with td-x509"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-x509-test 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    use super::*;

    /// TRUST.md: the corpus is an input of no other recipe, nor is this one
    /// or its program, so no image can hold either.
    #[test]
    fn only_this_check_reads_the_corpus() {
        for (stem, recipe) in crate::catalog::all() {
            let text = recipe.to_json().to_canonical();
            for (name, readers) in [
                (CORPUS, &["td-x509-test"][..]),
                (PROGRAM, &["td-x509-limbo", "td-x509-test"]),
                ("td-x509-test", &["td-x509-test"]),
            ] {
                let named = text.contains(&format!("\"{name}\""));
                assert_eq!(named, readers.contains(&stem), "{stem}: {name}");
            }
        }
    }
}
