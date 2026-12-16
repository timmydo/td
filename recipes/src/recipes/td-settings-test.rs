use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::allocation::{self, Alloc};

const SETTINGS: &str = "{in:td-settings}/bin/td-settings";
const FORGE: &str = "{in:td-forge}/bin/td-forge";

pub fn recipe() -> Recipe {
    let definition = Recipe::mesboot("td-settings-test", "1.0");
    let admission = Alloc::UNLIMITED;
    match plan(&admission) {
        Ok((steps, checks)) => definition
            .native_inputs(&["td-settings", "td-forge"])
            .steps(steps)
            .checks(checks),
        Err(_) => definition.native_inputs(&["settings-test-storage-refused"]),
    }
}

fn plan(admission: &Alloc) -> Result<(Vec<Step>, Vec<RecipeCheck>), allocation::Error> {
    let mut steps = Vec::new();
    for step in [
        Step::assert_static(&[SETTINGS, FORGE]),
        Step::run("{root}", &[SETTINGS, "--help"]),
        Step::run("{root}", &[FORGE, "worker", "diagnostics"]).env("HOME", "{root}"),
        Step::MkDir {
            path: "{out}".into(),
        },
        Step::WriteFile {
            path: "{out}/result".into(),
            content: "PASS: static Settings and unconfigured worker diagnostics\n".into(),
            exec: false,
        },
    ] {
        allocation::push_in(admission, &mut steps, step)?;
    }
    let mut checks = Vec::new();
    allocation::push_in(
        admission,
        &mut checks,
        RecipeCheck::new("exec \"$TD_RECIPE_EVAL\" check-run td-settings-test 1\n")
            .with_runner(CheckRunner::BuildOnly),
    )?;
    Ok((steps, checks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_settings_and_read_only_worker_probe() {
        let recipe = recipe();
        assert_eq!(recipe.native_inputs.unwrap(), ["td-settings", "td-forge"]);
        assert_eq!(recipe.checks.unwrap().len(), 1);
        let steps = recipe.steps.unwrap();
        assert!(matches!(
            steps.first(), Some(Step::AssertStatic { paths }) if paths == &[SETTINGS, FORGE]
        ));
        assert!(
            matches!(steps.get(1), Some(Step::Run { argv, .. }) if argv == &[SETTINGS, "--help"])
        );
        assert!(
            matches!(steps.get(2), Some(Step::Run { argv, .. }) if argv == &[FORGE, "worker", "diagnostics"])
        );
        assert!(matches!(
            steps.last(), Some(Step::WriteFile { path, .. }) if path == "{out}/result"
        ));
    }
}
