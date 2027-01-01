use crate::check_runner::RecipeCheckRunner;
use td_recipe::catalog;

pub(crate) fn run_build_only(runner: &RecipeCheckRunner, stem: &str) -> Result<(), String> {
    runner.prepare_recipe_target(stem)?;
    let build_out = runner.build_plan(stem)?;
    if catalog::lookup(stem).is_some_and(|recipe| recipe.application.is_some()) {
        let report = runner.application_store_closure(stem, &build_out)?;
        print!("{report}");
    }
    println!("PASS: {stem} recipe check completed through build-plan --auto");
    Ok(())
}
