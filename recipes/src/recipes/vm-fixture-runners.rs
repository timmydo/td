use crate::shared::{split_target_debug, target_rustc};
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};

// vm-fixture-runners: builds the static runners for td-svc's, td-authd's,
// td-time's and td-luks's disposable-VM proofs with td's target toolchain.
//
// Each runner is both the host driver that boots its guest and the guest's
// PID 1: it copies its own executable into the initramfs as
// /init. A guest initramfs has no loader and no libraries, so every runner
// must be a static ET_EXEC; the target graph's glibc links one on any host.
// The runners are host diagnostics: no image or other recipe consumes this
// output, and the guest programs they boot come from their own recipes.
//
// The committed trees are staged as one local source so the runners'
// `#[path]` modules and `include_bytes!` fixtures (td-luks's captured
// headers are binary) resolve exactly as they do in the checkout.
const TREE: &str = "{src}/tree";
const MAIN_TREE: &str = "td-svc";
const SIBLING_TREES: &[&str] = &[
    "td-authd",
    "td-time",
    "td-calendar",
    "td-fs",
    "engine",
    "td-luks",
    "td-fido",
    "td-json",
    "td-std",
    "td-alloc",
    "td-encoding",
];

/// Library name, crate root and the libraries it links, built as rlibs
/// for the td-luks runners that call td-luks itself.
const LIBRARIES: &[(&str, &str, &[&str])] = &[
    ("td_std", "td-std/src/lib.rs", &[]),
    ("td_fido", "td-fido/src/lib.rs", &[]),
    ("td_alloc", "td-alloc/src/owned.rs", &["td_std"]),
    ("td_json", "td-json/src/lib.rs", &["td_alloc", "td_std"]),
    (
        "td_luks",
        "td-luks/src/lib.rs",
        &["td_fido", "td_json", "td_std"],
    ),
];

/// Output name, crate source, panic=abort, and the libraries it links.
/// The rlibs and the runners that link them build with panic=abort, the
/// panic strategy td-luks's own release profile uses; a runner links only
/// crates built with its own strategy.
const RUNNERS: &[(&str, &str, bool, &[&str])] = &[
    ("pair-vm", "td-svc/tests/pair_vm.rs", false, &[]),
    ("terminal-vm", "td-authd/tests/launch_vm.rs", false, &[]),
    ("clock-vm", "td-time/fixtures/clock_vm.rs", false, &[]),
    (
        "luks-activation",
        "td-luks/fixtures/activation.rs",
        false,
        &[],
    ),
    ("luks-generate", "td-luks/fixtures/generate.rs", false, &[]),
    (
        "luks-generate-reencrypt",
        "td-luks/fixtures/generate_reencrypt.rs",
        true,
        &["td_json"],
    ),
    (
        "luks-metadata",
        "td-luks/fixtures/metadata.rs",
        true,
        &["td_luks", "td_json", "td_fido"],
    ),
    (
        "luks-reencryption",
        "td-luks/fixtures/reencryption.rs",
        true,
        &["td_luks", "td_json"],
    ),
];

/// Where td-luks's helpers live: standalone sources, not Cargo targets.
const LUKS_FIXTURES: &str = "td-luks/fixtures/";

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
    "-L",
    "dependency={root}",
];

fn externs(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .flat_map(|name| {
            [
                "--extern".to_string(),
                format!("{name}={{root}}/lib{name}.rlib"),
            ]
        })
        .collect()
}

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
    for (name, source, dependencies) in LIBRARIES {
        let output = format!("{{root}}/lib{name}.rlib");
        let source = format!("{TREE}/{source}");
        let dependencies = externs(dependencies);
        let mut args: Vec<&str> = PROFILE.to_vec();
        args.extend(["-C", "panic=abort", "--crate-type", "rlib"]);
        args.extend(["--crate-name", name, "-o", &output]);
        args.extend(dependencies.iter().map(String::as_str));
        args.push(&source);
        steps.push(target_rustc(TREE, rustc, &args).env("SOURCE_DATE_EPOCH", "1"));
    }
    let mut outputs = Vec::new();
    for (name, source, abort, dependencies) in RUNNERS {
        let output = format!("{{out}}/bin/{name}");
        let luks = source.starts_with(LUKS_FIXTURES);
        let source = format!("{TREE}/{source}");
        let dependencies = externs(dependencies);
        let mut args: Vec<&str> = PROFILE.to_vec();
        if *abort {
            args.extend(["-C", "panic=abort"]);
        }
        // td-luks's helpers are no Cargo target, so no clippy leg sees them:
        // the recipe itself refuses their unused code.
        if luks {
            args.extend(["-D", "unused"]);
        }
        args.extend(["-o", &output]);
        args.extend(dependencies.iter().map(String::as_str));
        args.push(&source);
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
    fn every_runner_and_library_source_is_inside_a_staged_tree() {
        let recipe = recipe();
        let mut staged = vec![recipe.local_source.clone().unwrap_or_default()];
        staged.extend(recipe.local_source_trees.clone().unwrap_or_default());
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        for source in LIBRARIES
            .iter()
            .map(|(_, source, _)| *source)
            .chain(RUNNERS.iter().map(|(_, source, _, _)| *source))
        {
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
        for (name, ..) in RUNNERS {
            let output = format!("{{out}}/bin/{name}");
            assert!(
                asserted.contains(&output),
                "{output} is not asserted static"
            );
        }
    }
}
