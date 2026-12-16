use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::allocation::{self, Alloc};

const MUX: &str = "{in:td-mux}/bin/td-mux";
const SANDBOX: &str = "{in:td-sandbox}/bin/td-sandbox";

pub fn recipe() -> Recipe {
    let definition = Recipe::mesboot("td-mux-test", "1.0");
    let admission = Alloc::UNLIMITED;
    match plan(&admission) {
        Ok((steps, checks)) => definition
            .native_inputs(&["td-mux", "td-sandbox"])
            .steps(steps)
            .checks(checks),
        Err(_) => definition.native_inputs(&["mux-test-storage-refused"]),
    }
}

fn plan(admission: &Alloc) -> Result<(Vec<Step>, Vec<RecipeCheck>), allocation::Error> {
    let mut steps = Vec::new();
    for step in [
        Step::assert_static(&[MUX, SANDBOX]),
        Step::run("{root}", &[SANDBOX, "--help"]),
        Step::run("{root}", &[MUX, "selftest"]),
        Step::MkDir {
            path: "{out}".into(),
        },
        Step::WriteFile {
            path: "{out}/result".into(),
            content: "PASS: static td-mux redraw and shell selection, static sandbox client\n"
                .into(),
            exec: false,
        },
    ] {
        allocation::push_in(admission, &mut steps, step)?;
    }
    let mut checks = Vec::new();
    allocation::push_in(
        admission,
        &mut checks,
        RecipeCheck::new("exec \"$TD_RECIPE_EVAL\" check-run td-mux-test 1\n")
            .with_runner(CheckRunner::BuildOnly),
    )?;
    Ok((steps, checks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_target_tools_are_static_and_run_without_an_account() {
        let recipe = recipe();
        assert_eq!(recipe.native_inputs.unwrap(), ["td-mux", "td-sandbox"]);
        assert_eq!(recipe.checks.unwrap().len(), 1);
        let steps = recipe.steps.unwrap();
        let (result, probes) = steps.split_last().unwrap();
        assert!(matches!(
            result, Step::WriteFile { path, content, .. }
                if path == "{out}/result" && content.contains("td-mux") && content.contains("sandbox")
        ));
        assert!(matches!(
            probes.first(), Some(Step::AssertStatic { paths }) if paths == &[MUX, SANDBOX]
        ));
        for expected in [[MUX, "selftest"], [SANDBOX, "--help"]] {
            assert!(probes
                .iter()
                .any(|step| matches!(step, Step::Run { argv, .. } if argv == &expected)));
        }
    }
}
