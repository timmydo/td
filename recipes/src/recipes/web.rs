//! The `web` application: td-web, td's own document browser
//! (td-web/DESIGN.md), as a static package on the data-only static runtime.
//! Unlike mail and news it runs under its own service account, not as the
//! login user, so it has no `/bin` link: its launcher card starts
//! `system-x86-64`'s `[web]` unit, which runs it beside a fetch service of
//! its own (`[web-fetch]`). It keeps nothing between runs and needs no
//! configuration, so td-firstboot provisions none.
use crate::application::ApplicationDeclaration;
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::launcher::LauncherDeclaration;
use td_engine::permissions::{BusAccess, PermissionPolicy, PermissionSocket};

const APPLICATION_NAME: &str = crate::shared::TD_WEB_NAME;
const APPLICATION_ENTRY: &str = crate::shared::TD_WEB_ENTRY;
const APPLICATION_DISPLAY_NAME: &str = crate::shared::TD_WEB_DISPLAY_NAME;
const APPLICATION_SEARCH_TERMS: &[&str] = crate::shared::TD_WEB_SEARCH_TERMS;
/// The source-built static binary this package wraps, and its recipe.
const PROGRAM: &str = "td-web";
const PROGRAM_RECIPE: &str = "td-web";
/// The notice of the WHATWG data td-charset compiles into td-web
/// (BSD-3-Clause, whose second clause asks a binary distribution to carry
/// it), copied from the `td-charset-notice` recipe into the package.
const CHARSET_NOTICE: &str = "{in:td-charset-notice}/share/licenses/td-charset/LICENSE-WHATWG";
const CHARSET_NOTICE_SHIPPED: &str = "{out}/files/share/licenses/td-charset/LICENSE-WHATWG";
const UNICODE_NOTICE: &str = "{in:td-charset-notice}/share/licenses/td-unicode/LICENSE-UNICODE";
const UNICODE_NOTICE_SHIPPED: &str = "{out}/files/share/licenses/td-unicode/LICENSE-UNICODE";
/// The notice of the filter lists td-adblock compiles into td-web
/// (EasyList and EasyPrivacy, whose licences ask for their attribution
/// and licence beside a copy), copied from the `td-adblock-notice` recipe
/// into the package.
const ADBLOCK_NOTICE: &str = "{in:td-adblock-notice}/share/licenses/td-adblock/LICENSE-EASYLIST";
const ADBLOCK_NOTICE_SHIPPED: &str = "{out}/files/share/licenses/td-adblock/LICENSE-EASYLIST";
/// td-web's link intake (td-web/src/links.rs): the setting that turns it
/// on, and the names it holds one of.
const LINKS_SETTING: &str = "WEB_LINKS_FROM";
const LINKS_FROM: &str = "portal";
const LINKS_NAMES: &str = "org.td.web.*";

pub fn recipe() -> Recipe {
    // td-web is no other program's `BROWSER`, and opens nothing through
    // one of its own; it takes the links the portal's OpenURI hands it
    // when a caller asks for td-web (td-web/DESIGN.md §7,
    // applications/portals.md#order, OpenURI), which this setting turns on.
    let Ok(declaration) = ApplicationDeclaration::new("static-runtime", APPLICATION_ENTRY)
        .and_then(|declaration| declaration.with_environment(LINKS_SETTING, LINKS_FROM))
    else {
        return invalid_recipe("declaration");
    };
    let Ok(launcher) = LauncherDeclaration::new(APPLICATION_DISPLAY_NAME, APPLICATION_SEARCH_TERMS)
    else {
        return invalid_recipe("launcher");
    };
    // The fetch socket, its one way to the network (no `shared=network`),
    // and the Wayland socket it draws in. No filesystem grant: it keeps
    // nothing between runs. No terminal. One bus name, under `org.td.web.*`,
    // where the portal finds td-web to hand it a link. `memory-high` is
    // 672 MiB for td-web's worst on a 3840x2160 output, 670.8 MB: its own
    // memory with three window buffers (145 MB), td-ui's atlas pages
    // (13.5), a 16 MiB body for each of four fetches out (67.1), eight
    // subresource bodies of 4 MiB (33.6), the cookie jar and its headers
    // (2.2), the filter lists' index and their text (6.8), td-layout's
    // working allowance (67.1) and the page budgets'
    // root, `PAGES` of 320 MiB with its
    // control blocks (335.5) (td-web/DESIGN.md §10, "The jail", which
    // `the_page_budgets_fit_the_jail` holds to these figures).
    // `memory-max` is 800 MiB, 128 MiB above it.
    // The tasks hold the window's thread, td-ui's, the render thread, up
    // to four fetch threads and eight subresource threads with room, since
    // td-svc does not restart a program that exits on the cap.
    let Ok(permissions) = PermissionPolicy::new()
        .with_socket(PermissionSocket::Wayland)
        .and_then(|permissions| permissions.with_socket(PermissionSocket::Fetch))
        .and_then(|permissions| permissions.with_session_bus(LINKS_NAMES, BusAccess::Own))
        .and_then(|permissions| permissions.with_memory_high(672 * 1024 * 1024))
        .and_then(|permissions| permissions.with_memory_max(800 * 1024 * 1024))
        .and_then(|permissions| permissions.with_pids_max(32))
        .and_then(|permissions| permissions.with_cpu_max(100_000, 100_000))
    else {
        return invalid_recipe("permissions");
    };

    Recipe::mesboot(APPLICATION_NAME, "0.1")
        .inputs(&[PROGRAM_RECIPE, "td-charset-notice", "td-adblock-notice"])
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
            // as news's does: the build-ID-matched companion at the
            // runtime's own path below `lib/debug`, the assembly-exception
            // marker at that tree's root, both outside `files/`.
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
            // A copy, as the validator admits before it; it fails the build
            // if the notice is not there.
            Step::CopyFile {
                file: CHARSET_NOTICE.into(),
                to: CHARSET_NOTICE_SHIPPED.into(),
                exec: false,
            },
            Step::CopyFile {
                file: ADBLOCK_NOTICE.into(),
                to: ADBLOCK_NOTICE_SHIPPED.into(),
                exec: false,
            },
            Step::CopyFile {
                file: UNICODE_NOTICE.into(),
                to: UNICODE_NOTICE_SHIPPED.into(),
                exec: false,
            },
            Step::validate_static_application(&declaration),
        ])
        .application(declaration)
        .application_launcher(launcher)
        .application_permissions(permissions)
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check web: package the source-built static td-web as the web application without executing it"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run web 1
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
    fn web_is_one_static_window_application_with_fetch_and_no_network() {
        let recipe = recipe();
        let declaration = recipe.application.as_ref().expect("declaration");
        assert_eq!(declaration.runtime(), "static-runtime");
        assert_eq!(declaration.entry(), APPLICATION_ENTRY);
        assert_eq!(declaration.alias(), None);
        // Not BROWSER, and no opener shipped beside it: the link intake's
        // setting alone.
        assert_eq!(
            declaration.environment().collect::<Vec<_>>(),
            vec![("WEB_LINKS_FROM", "portal")]
        );
        assert_eq!(
            recipe.inputs,
            Some(vec![
                PROGRAM_RECIPE.into(),
                "td-charset-notice".into(),
                "td-adblock-notice".into()
            ])
        );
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
            "format=2\n\n[Context]\nsockets=wayland;fetch\n\n[Session Bus Policy]\norg.td.web.*=own\n\n[Resources]\nmemory-high=704643072\nmemory-max=838860800\npids-max=32\ncpu-max=100000 100000\n"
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
        // td-charset's notice ships in the package, copied from the recipe
        // that writes td-charset's retained licence byte for byte (its own
        // test holds that), into the package's shared licences.
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyFile { file, to, exec: false }
                if file == "{in:td-charset-notice}/share/licenses/td-charset/LICENSE-WHATWG"
                    && to == "{out}/files/share/licenses/td-charset/LICENSE-WHATWG"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyFile { file, to, exec: false }
                if file == "{in:td-charset-notice}/share/licenses/td-unicode/LICENSE-UNICODE"
                    && to == "{out}/files/share/licenses/td-unicode/LICENSE-UNICODE"
        )));
        // So does the filter lists' (td-adblock-notice holds it to
        // td-adblock's retained copy).
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyFile { file, to, exec: false }
                if file == "{in:td-adblock-notice}/share/licenses/td-adblock/LICENSE-EASYLIST"
                    && to == "{out}/files/share/licenses/td-adblock/LICENSE-EASYLIST"
        )));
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
