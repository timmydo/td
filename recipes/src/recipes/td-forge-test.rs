use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

use td_engine::allocation::{self, Alloc};

const FORGE: &str = "{in:td-forge}/bin/td-forge";
const DATABASE: &str = "{in:td-db-server}/bin/td-db-server";
const HTTPS: &str = "{in:td-https}/bin/td-https";

pub fn recipe() -> Recipe {
    let definition = Recipe::mesboot("td-forge-test", "1.0");
    match plan(&Alloc::UNLIMITED) {
        Ok((steps, checks)) => definition
            .build_root()
            .native_inputs(&[
                "td-forge",
                "td-db-server",
                "td-https",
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
        Step::assert_static(&[FORGE, DATABASE, HTTPS]),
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
        Step::WriteFile {
            path: "{src}/temp_dir.rs".into(),
            content: include_str!("../../../td-fs/src/temp_dir.rs").into(),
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
        Step::run("{root}", &["{out}/bin/probe", "disabled", FORGE]),
        Step::run("{root}", &["{out}/bin/probe", "gateway", HTTPS]),
        Step::WriteFile {
            path: "{out}/result".into(),
            content:
                "PASS: disabled workers and web services exited, the forge opened a public store, td-db verified the private schema and td-https required explicit CA terms\n"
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
echo ">> recipe-check td-forge-test: exercise the static forge, database and HTTPS gateway"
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
    fn static_binaries_and_the_private_schema_are_required() {
        let (steps, checks) = plan(&Alloc::UNLIMITED).unwrap();
        assert_eq!(checks.len(), 1);
        assert!(
            matches!(steps.first(), Some(Step::AssertStatic {paths}) if paths == &[FORGE, DATABASE, HTTPS])
        );
        assert!(steps
            .iter()
            .any(|step| matches!(step, Step::WriteFile { content, .. }
        if content == include_str!("../../../td-forge/forge.tdb"))));
        for expected in [
            &[FORGE, "public-status", "{root}/public"][..],
            &[DATABASE, "verify", "--store", "{root}/store"],
            &["{out}/bin/probe", "disabled", FORGE],
            &["{out}/bin/probe", "gateway", HTTPS],
        ] {
            assert!(steps
                .iter()
                .any(|step| matches!(step, Step::Run {argv, ..} if argv == expected)));
        }
    }
}
