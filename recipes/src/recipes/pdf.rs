//! The `pdf` application: td-pdf-view, td's PDF viewer (td-pdf/DESIGN.md
//! §8.4, §8.5), as a static package on the data-only static runtime. It
//! runs under its own service account, as web does, so it has no `/bin`
//! link: its launcher card starts `system-x86-64`'s `[pdf]` unit, empty,
//! and the desktop portal hands it the documents the person gives it on
//! the open-with card, copied into its own `~/Opened`. It reaches no
//! network and keeps nothing between runs, so td-firstboot provisions no
//! configuration.
use crate::application::ApplicationDeclaration;
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::launcher::LauncherDeclaration;
use td_engine::permissions::{BusAccess, FilesystemAccess, PermissionPolicy, PermissionSocket};

const APPLICATION_NAME: &str = crate::shared::TD_PDF_NAME;
const APPLICATION_ENTRY: &str = crate::shared::TD_PDF_ENTRY;
const APPLICATION_DISPLAY_NAME: &str = crate::shared::TD_PDF_DISPLAY_NAME;
const APPLICATION_SEARCH_TERMS: &[&str] = crate::shared::TD_PDF_SEARCH_TERMS;
/// The source-built static binary this package wraps, and its recipe.
const PROGRAM: &str = "td-pdf-view";
const PROGRAM_RECIPE: &str = "td-pdf-view";
/// td-pdf-view's document intake (td-pdf-view/src/intake.rs): the setting
/// that turns it on, and the names it holds one of.
const DOCUMENTS_SETTING: &str = "PDF_DOCUMENTS_FROM";
const DOCUMENTS_FROM: &str = "portal";
const DOCUMENTS_NAMES: &str = "org.td.pdf.*";
/// Where the portal's copies are: the application's own `Opened`, which
/// root prepares and maps writable for the portal alone
/// (td-authd/DESIGN.md, "Portal handoff").
const HANDOFF: &str = "~/Opened";

pub fn recipe() -> Recipe {
    let Ok(declaration) = ApplicationDeclaration::new("static-runtime", APPLICATION_ENTRY)
        .and_then(|declaration| declaration.with_environment(DOCUMENTS_SETTING, DOCUMENTS_FROM))
    else {
        return invalid_recipe("declaration");
    };
    let Ok(launcher) = LauncherDeclaration::new(APPLICATION_DISPLAY_NAME, APPLICATION_SEARCH_TERMS)
    else {
        return invalid_recipe("launcher");
    };
    // The Wayland socket it draws in; its handoff directory read-only, never
    // created by the jail; one bus name, under `org.td.pdf.*`, where the
    // portal finds it to hand it a document. No network, no fetch service,
    // no terminal. `memory-high` is 2497 MiB, the sum of the budgets it
    // chooses (td-pdf/DESIGN.md §8.4) while a handed document replaces the
    // one shown, both live until the new one opens: the window's 64 MiB,
    // td-ui's three window buffers on a 3840x2160 output (99.5 MB) with its
    // atlas pages (13.5), and twice a document's own, its 768, one tile's
    // 192, its display lists' 128 and its painted tiles' 65. So a budget
    // refuses before the cap; a document the portal hands it is at most
    // 64 MiB, far under them. `memory-max` is 2625 MiB, 128 MiB above it.
    // The tasks hold the window's thread, td-ui's, two render threads, the
    // opening worker and the intake's two with room, since td-svc does not
    // restart a program that exits on the cap.
    let Ok(permissions) = PermissionPolicy::new()
        .with_socket(PermissionSocket::Wayland)
        .and_then(|permissions| {
            permissions.with_filesystem(HANDOFF, FilesystemAccess::ReadOnly, false)
        })
        .and_then(|permissions| permissions.with_session_bus(DOCUMENTS_NAMES, BusAccess::Own))
        .and_then(|permissions| permissions.with_memory_high(2497 * 1024 * 1024))
        .and_then(|permissions| permissions.with_memory_max(2625 * 1024 * 1024))
        .and_then(|permissions| permissions.with_pids_max(16))
        .and_then(|permissions| permissions.with_cpu_max(100_000, 100_000))
    else {
        return invalid_recipe("permissions");
    };

    Recipe::mesboot(APPLICATION_NAME, "0.1")
        .inputs(&[PROGRAM_RECIPE])
        .payload_inputs(&["static-runtime"])
        .steps(vec![
            Step::MkDir {
                path: "{out}/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec![format!("{{in:{PROGRAM_RECIPE}}}/bin/{PROGRAM}")],
                dest: "{out}/files/bin".into(),
            },
            // The profiler's companion contract follows the copied runtime,
            // as web's does: the build-ID-matched companion at the runtime's
            // own path below `lib/debug`, the assembly-exception marker at
            // that tree's root, both outside `files/`.
            Step::MkDir {
                path: "{out}/lib/debug/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec![format!(
                    "{{in:{PROGRAM_RECIPE}}}/lib/debug/bin/{PROGRAM}.debug"
                )],
                dest: "{out}/lib/debug/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec![format!(
                    "{{in:{PROGRAM_RECIPE}}}/lib/debug/.td-assembly-exception"
                )],
                dest: "{out}/lib/debug".into(),
            },
            Step::validate_static_application(&declaration),
        ])
        .application(declaration)
        .application_launcher(launcher)
        .application_permissions(permissions)
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check pdf: package the source-built static td-pdf-view as the pdf application without executing it"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run pdf 1
"#,
        )
        .with_runner(CheckRunner::BuildOnly)])
}

fn invalid_recipe(field: &str) -> Recipe {
    Recipe::mesboot(APPLICATION_NAME, "0.1").steps(vec![Step::Require {
        paths: vec![format!("{{out}}/invalid-application-{field}")],
        exec: false,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pdf_is_one_static_window_application_with_its_handoff_and_no_network() {
        let recipe = recipe();
        let declaration = recipe.application.as_ref().expect("declaration");
        assert_eq!(declaration.runtime(), "static-runtime");
        assert_eq!(declaration.entry(), APPLICATION_ENTRY);
        assert_eq!(declaration.alias(), None);
        // The document intake's setting alone: no BROWSER or opener.
        assert_eq!(
            declaration.environment().collect::<Vec<_>>(),
            vec![("PDF_DOCUMENTS_FROM", "portal")]
        );
        assert_eq!(recipe.inputs, Some(vec![PROGRAM_RECIPE.into()]));
        assert_eq!(recipe.payload_inputs, Some(vec!["static-runtime".into()]));
        let launcher = recipe.application_launcher.as_ref().expect("launcher");
        assert_eq!(launcher.display_name(), APPLICATION_DISPLAY_NAME);
        assert_eq!(
            launcher.search_terms().collect::<Vec<_>>(),
            APPLICATION_SEARCH_TERMS
        );
        let permissions = recipe
            .application_permissions
            .as_ref()
            .expect("permissions");
        assert!(!permissions.network());
        assert!(!permissions.terminal());
        assert_eq!(permissions.session_bus().count(), 1);
        assert_eq!(
            permissions.to_keyfile(),
            "format=2\n\n[Context]\nsockets=wayland\n\n[Filesystem]\n~/Opened=ro\n\n[Session Bus Policy]\norg.td.pdf.*=own\n\n[Resources]\nmemory-high=2618294272\nmemory-max=2752512000\npids-max=16\ncpu-max=100000 100000\n"
        );
        let steps = recipe.steps.as_ref().expect("steps");
        for (file, dest) in [
            (
                format!("{{in:{PROGRAM_RECIPE}}}/bin/{PROGRAM}"),
                "{out}/files/bin",
            ),
            (
                format!("{{in:{PROGRAM_RECIPE}}}/lib/debug/bin/{PROGRAM}.debug"),
                "{out}/lib/debug/files/bin",
            ),
            (
                format!("{{in:{PROGRAM_RECIPE}}}/lib/debug/.td-assembly-exception"),
                "{out}/lib/debug",
            ),
        ] {
            assert!(steps.iter().any(|step| matches!(
                step,
                Step::CopyFiles { files, dest: to } if files == &[file.clone()] && to == dest
            )));
        }
        assert!(
            !steps
                .iter()
                .any(|step| matches!(step, Step::CopyTree { .. })),
            "a tree copy may not precede the static validator"
        );
        assert!(matches!(
            steps.last(),
            Some(Step::ValidateStaticApplication { entry, runtime })
                if entry == APPLICATION_ENTRY && runtime == "static-runtime"
        ));
    }
}
