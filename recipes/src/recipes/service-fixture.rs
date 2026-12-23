//! The program `native-boot-services` packs into its fixture bundles
//! (INTEGRATION.md). A static PIE, as every bundle program is; no image
//! holds it.
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

use td_engine::allocation::{self, Alloc};

const PROGRAM: &str = "{out}/bin/service-probe";

pub fn recipe() -> Recipe {
    let definition = Recipe::mesboot("service-fixture", "0.1");
    match plan(&Alloc::UNLIMITED) {
        Ok((steps, checks)) => definition
            .build_root()
            .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
            .steps(steps)
            .checks(checks),
        // The infallible registry must never accept an incomplete recipe.
        Err(_) => definition.native_inputs(&["service-fixture-storage-refused"]),
    }
}

fn plan(admission: &Alloc) -> Result<(Vec<Step>, Vec<RecipeCheck>), allocation::Error> {
    let mut steps = Vec::new();
    for step in [
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::MkDir {
            path: "{src}".into(),
        },
        Step::WriteFile {
            path: "{src}/service_probe.rs".into(),
            content: include_str!("../fixtures/service_probe.rs").into(),
            exec: false,
        },
        // rustc's own relocation model, which with a static C runtime links
        // a static PIE.
        crate::shared::target_rustc(
            "{src}",
            "{in:rust-toolchain}/bin/rustc",
            &[
                "--edition",
                "2021",
                "-C",
                "opt-level=s",
                "--target",
                "x86_64-unknown-linux-gnu",
                "-C",
                "target-feature=+crt-static",
                "-C",
                "panic=abort",
                "-o",
                PROGRAM,
                "{src}/service_probe.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        crate::shared::split_target_debug("{out}"),
        Step::assert_static(&[PROGRAM]),
    ] {
        allocation::push_in(admission, &mut steps, step)?;
    }
    let mut checks = Vec::new();
    allocation::push_in(
        admission,
        &mut checks,
        RecipeCheck::new(
            r#"
echo ">> recipe-check service-fixture: build the service bundle oracle's program"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run service-fixture 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly),
    )?;
    Ok((steps, checks))
}
