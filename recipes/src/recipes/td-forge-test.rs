use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

use td_engine::allocation::{self, Alloc};

const FORGE: &str = "{in:td-forge}/bin/td-forge";
const DATABASE: &str = "{in:td-db-server}/bin/td-db-server";

pub fn recipe() -> Recipe {
    let definition = Recipe::mesboot("td-forge-test", "1.0");
    match plan(&Alloc::UNLIMITED) {
        Ok((steps, checks)) => definition
            .build_root()
            .native_inputs(&[
                "td-forge",
                "td-db-server",
                "rust-toolchain",
                "td-link",
                "glibc-x86-64",
            ])
            .steps(steps)
            .checks(checks),
        // The infallible registry must never accept an incomplete check.
        Err(_) => definition.native_inputs(&["forge-test-storage-refused"]),
    }
}

fn plan(admission: &Alloc) -> Result<(Vec<Step>, Vec<RecipeCheck>), allocation::Error> {
    let mut steps = Vec::new();
    for step in [
        Step::assert_static(&[FORGE, DATABASE]),
        Step::run("{root}", &[FORGE, "init-public", "{root}/public"]),
        Step::run("{root}", &[FORGE, "public-status", "{root}/public"]),
        Step::WriteFile {
            path: "{root}/forge.tdb".into(),
            content: include_str!("../../../td-forge/forge.tdb").into(),
            exec: false,
        },
        Step::run(
            "{root}",
            &[
                DATABASE,
                "create",
                "--store",
                "{root}/store",
                "--size",
                "64M",
                "--schema",
                "{root}/forge.tdb",
            ],
        ),
        Step::run("{root}", &[DATABASE, "verify", "--store", "{root}/store"]),
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::MkDir {
            path: "{src}".into(),
        },
        Step::WriteFile {
            path: "{src}/probe.rs".into(),
            content: include_str!("../fixtures/forge_probe.rs").into(),
            exec: false,
        },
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
                "relocation-model=static",
                "-C",
                "panic=abort",
                "-o",
                "{out}/bin/probe",
                "{src}/probe.rs",
            ],
        )
        .env("SOURCE_DATE_EPOCH", "1"),
        crate::shared::split_target_debug("{out}"),
        Step::assert_static(&["{out}/bin/probe"]),
        Step::WriteFile {
            path: "{out}/result".into(),
            content:
                "PASS: static forge opened a public store and td-db verified the private schema\n"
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
        RecipeCheck::new(
            r#"
echo ">> recipe-check td-forge-test: exercise both static target binaries"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run td-forge-test 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly),
    )?;
    Ok((steps, checks))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_static_binaries_and_the_private_schema_are_required() {
        let (steps, checks) = plan(&Alloc::UNLIMITED).unwrap();
        assert_eq!(checks.len(), 1);
        assert!(
            matches!(steps.first(), Some(Step::AssertStatic {paths}) if paths == &[FORGE, DATABASE])
        );
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::WriteFile { content, .. }
        if content == include_str!("../../../td-forge/forge.tdb"))));
        for expected in [
            &[FORGE, "public-status", "{root}/public"][..],
            &[DATABASE, "verify", "--store", "{root}/store"],
        ] {
            assert!(steps
                .iter()
                .any(|step| matches!(step, Step::Run {argv, ..} if argv == expected)));
        }
    }
}
