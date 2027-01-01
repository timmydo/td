use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::allocation::{self, Alloc};

const JOBS: &str = "{in:td-jobs}/bin/td-jobs";
const BACKUP: &str = "{in:td-mail-backup}/bin/td-mail-backup";

pub fn recipe() -> Recipe {
    let recipe = Recipe::mesboot("td-jobs-test", "1.0");
    let admission = Alloc::UNLIMITED;
    match plan(&admission) {
        Ok((steps, checks)) => recipe
            .native_inputs(&["td-jobs", "td-mail-backup"])
            .steps(steps)
            .checks(checks),
        Err(_) => recipe.native_inputs(&["jobs-test-storage-refused"]),
    }
}

fn plan(admission: &Alloc) -> Result<(Vec<Step>, Vec<RecipeCheck>), allocation::Error> {
    let mut steps = Vec::new();
    for step in [
        Step::assert_static(&[JOBS, BACKUP]),
        Step::run("{root}", &[JOBS, "--help"]),
        Step::run("{root}", &[BACKUP, "--help"]),
        Step::MkDir {
            path: "{out}".into(),
        },
        Step::WriteFile {
            path: "{out}/result".into(),
            content: "PASS: static personal job tools run without an account\n".into(),
            exec: false,
        },
    ] {
        allocation::push_in(admission, &mut steps, step)?;
    }
    let mut checks = Vec::new();
    allocation::push_in(
        admission,
        &mut checks,
        RecipeCheck::new("exec \"$TD_RECIPE_EVAL\" check-run td-jobs-test 1\n")
            .with_runner(CheckRunner::BuildOnly),
    )?;
    Ok((steps, checks))
}
