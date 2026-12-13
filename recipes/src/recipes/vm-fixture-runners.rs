use crate::shared::{split_target_debug, target_rustc};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

// vm-fixture-runners: builds the static runners for td-svc's, td-authd's
// and td-time's disposable-VM proofs with td's target toolchain.
//
// Each runner is both the host driver that boots its guest and the guest's
// PID 1: it copies its own executable into the initramfs as
// /init. A guest initramfs has no loader and no libraries, so every runner
// must be a static ET_EXEC; the target graph's glibc links one on any host.
// The runners are host diagnostics: no image or other recipe consumes this
// output, and the guest programs they boot come from their own recipes.
//
// The committed trees are staged as one local source so the runners'
// `#[path]` modules resolve exactly as they do in the checkout.
const TREE: &str = "{src}/tree";
const MAIN_TREE: &str = "td-svc";
const SIBLING_TREES: &[&str] = &["td-authd", "td-time", "td-calendar", "td-fs", "engine"];

/// Output name and crate source, by checkout path.
const RUNNERS: &[(&str, &str)] = &[
    ("pair-vm", "td-svc/tests/pair_vm.rs"),
    ("terminal-vm", "td-authd/tests/launch_vm.rs"),
    ("clock-vm", "td-time/fixtures/clock_vm.rs"),
];

const PROFILE: &[&str] = &[
    "--edition",
    "2021",
    "-C",
    "opt-level=2",
    "--target",
    "x86_64-unknown-linux-gnu",
    "-C",
    "target-feature=+crt-static",
    "-C",
    "relocation-model=static",
];

pub fn recipe() -> Recipe {
    let rustc = "{in:rust-toolchain}/bin/rustc";
    let mut steps = vec![
        Step::MkDir {
            path: "{out}/bin".into(),
        },
        Step::CopyTree {
            from: "{in:vm-fixture-runners-source}".into(),
            dest: TREE.into(),
        },
    ];
    let mut outputs = Vec::new();
    for (name, source) in RUNNERS {
        let output = format!("{{out}}/bin/{name}");
        let source = format!("{TREE}/{source}");
        let mut args: Vec<&str> = PROFILE.to_vec();
        args.extend(["-o", &output, &source]);
        steps.push(target_rustc(TREE, rustc, &args).env("SOURCE_DATE_EPOCH", "1"));
        outputs.push(output);
    }
    steps.push(Step::Require {
        paths: outputs.clone(),
        exec: true,
    });
    steps.push(split_target_debug("{out}"));
    let outputs: Vec<&str> = outputs.iter().map(String::as_str).collect();
    steps.push(Step::assert_static(&outputs));
    Recipe::mesboot("vm-fixture-runners", "0.1")
        .build_root()
        .native_inputs(&["rust-toolchain", "td-link", "glibc-x86-64"])
        .local_source(MAIN_TREE)
        .local_source_trees(SIBLING_TREES)
        .steps(steps)
        .checks(vec![RecipeCheck::new(
            "exec \"$TD_RECIPE_EVAL\" check-run vm-fixture-runners 1\n",
        )
        .with_runner(CheckRunner::BuildOnly)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_runner_source_is_inside_a_staged_tree() {
        let recipe = recipe();
        let mut staged = vec![recipe.local_source.clone().unwrap_or_default()];
        staged.extend(recipe.local_source_trees.clone().unwrap_or_default());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for (_, source) in RUNNERS {
            let tree = source.split('/').next().unwrap_or_default();
            assert!(
                staged.iter().any(|staged| staged == tree),
                "{source} is outside the staged trees {staged:?}"
            );
            assert!(root.join(source).is_file(), "{source} is missing");
        }
    }

    #[test]
    fn every_runner_is_asserted_static() {
        let recipe = recipe();
        let steps = recipe.steps.unwrap_or_default();
        let asserted = steps
            .iter()
            .find_map(|step| match step {
                Step::AssertStatic { paths } => Some(paths.clone()),
                _ => None,
            })
            .unwrap_or_default();
        for (name, _) in RUNNERS {
            let output = format!("{{out}}/bin/{name}");
            assert!(
                asserted.contains(&output),
                "{output} is not asserted static"
            );
        }
    }
}
