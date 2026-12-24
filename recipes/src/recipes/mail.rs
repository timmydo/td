//! The `mail` application: td-mail, td's JMAP mail client, as a static
//! package on the data-only static runtime. It opens a td-ui window of its own
//! when its launcher card starts it (at boot only on an oracle's, through
//! `system-x86-64`'s `[mail]` unit) and reads
//! `$XDG_CONFIG_HOME/td-mail/config.toml`, which
//! td-firstboot provisions once in the login user's own configuration directory. Saved
//! attachments land in the writable `Downloads` grant, the directory Firefox shares.
//! Composing is in td-mail's own window, in td-ui's editor pane the
//! crate embeds (applications/updates.md#td-mail-and-td-news, "Composing in place"), so the
//! package ships no editor and its manifest names none.
use crate::application::ApplicationDeclaration;
use crate::types::{CheckRunner, Recipe, RecipeCheck, Step};
use td_engine::launcher::LauncherDeclaration;
use td_engine::permissions::{PermissionPolicy, PermissionSocket};

const APPLICATION_NAME: &str = crate::shared::TD_MAIL_NAME;
const APPLICATION_ENTRY: &str = crate::shared::TD_MAIL_ENTRY;
const APPLICATION_DISPLAY_NAME: &str = crate::shared::TD_MAIL_DISPLAY_NAME;
const APPLICATION_SEARCH_TERMS: &[&str] = crate::shared::TD_MAIL_SEARCH_TERMS;
/// The source-built static binary this package wraps, and its recipe.
const PROGRAM: &str = "td-mail";
const PROGRAM_RECIPE: &str = "td-mail";
/// The link opener the manifest names as `$BROWSER`: td-ui's opener runs
/// it with the link, and it hands the link to the portal's `OpenURI`
/// (applications/updates.md#opening-links-and-attachments).
const OPENER: &str = "td-open";
const OPENER_ENTRY: &str = "/app/bin/td-open";
/// The other browser td-mail opens a page's link in with Shift held: the
/// same opener, asking the portal for td-web
/// (applications/updates.md#opening-links-and-attachments).
const OTHER_BROWSER: &str = "/app/bin/td-open --with web";

pub fn recipe() -> Recipe {
    let Ok(declaration) = ApplicationDeclaration::new("static-runtime", APPLICATION_ENTRY)
        .and_then(|declaration| declaration.with_environment("BROWSER", OPENER_ENTRY))
        // Saved attachments open through the same helper, by descriptor.
        .and_then(|declaration| declaration.with_environment("OPENER", OPENER_ENTRY))
        .and_then(|declaration| declaration.with_environment("OTHER_BROWSER", OTHER_BROWSER))
    else {
        return invalid_recipe("declaration");
    };
    let Ok(launcher) = LauncherDeclaration::new(APPLICATION_DISPLAY_NAME, APPLICATION_SEARCH_TERMS)
    else {
        return invalid_recipe("launcher");
    };
    // The fetch socket for the protocol the program speaks
    // (applications/updates.md#td-mail-and-td-news; no network of its own) and
    // the Wayland socket, which is the window the program draws in as well as the one the jail
    // requires of every application. No terminal grant: the client draws through td-ui, and a pty
    // would be a descriptor nothing reads. The credential client and the link opener need only the
    // default portal grant; mail still owns no bus name.
    let Ok(permissions) = PermissionPolicy::new()
        .with_socket(PermissionSocket::Wayland)
        .and_then(|permissions| permissions.with_socket(PermissionSocket::Fetch))
        // A message's pages are made on a thread of their own, whose
        // allocator arena keeps its peak beside the window's renderings
        // (td-mail/README.md, "Memory"); two attachments' bodies of 8 MiB
        // may be held at once beside it, and the rule keeps room over them.
        .and_then(|permissions| permissions.with_memory_high(352 * 1024 * 1024))
        .and_then(|permissions| permissions.with_memory_max(416 * 1024 * 1024))
        // Tasks, threads included: the client keeps a backend thread per
        // configured account, the page thread, and one connector beside
        // the window's, and
        // td-svc will not restart a program that exits on the cap (a
        // backend it cannot start fails td-mail's start), so the
        // fixture's 32 rather than a tighter number.
        .and_then(|permissions| permissions.with_pids_max(32))
        .and_then(|permissions| permissions.with_cpu_max(50_000, 100_000))
    else {
        return invalid_recipe("permissions");
    };

    Recipe::mesboot(APPLICATION_NAME, "0.1")
        .inputs(&[PROGRAM_RECIPE, "td-secret", OPENER, "td-charset-notice"])
        .payload_inputs(&["static-runtime"])
        .steps(vec![
            Step::MkDir {
                path: "{out}/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec![format!("{{in:{PROGRAM_RECIPE}}}/bin/{PROGRAM}")],
                dest: "{out}/files/bin".into(),
            },
            // The profiler's companion contract follows the copied runtime: the
            // object index expects its build-ID-matched debug companion at the
            // runtime's own path below this package's `lib/debug`, and reads
            // the assembly-exception marker at that tree's root. Both sit outside
            // `files/`, where the jail never looks, and the producing output
            // is not in the image's closure. MkDir and CopyFiles are the
            // materialization steps the planner lets precede the validator.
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
            Step::CopyFiles {
                files: vec!["{in:td-secret}/bin/td-secret".into()],
                dest: "{out}/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec!["{in:td-secret}/lib/debug/bin/td-secret.debug".into()],
                dest: "{out}/lib/debug/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec![format!("{{in:{OPENER}}}/bin/{OPENER}")],
                dest: "{out}/files/bin".into(),
            },
            Step::CopyFiles {
                files: vec![format!("{{in:{OPENER}}}/lib/debug/bin/{OPENER}.debug")],
                dest: "{out}/lib/debug/files/bin".into(),
            },
            Step::CopyFile {
                file: "{in:td-charset-notice}/share/licenses/td-unicode/LICENSE-UNICODE".into(),
                to: "{out}/files/share/licenses/td-unicode/LICENSE-UNICODE".into(),
                exec: false,
            },
            Step::CopyFile {
                file: "{in:td-charset-notice}/share/licenses/td-charset/LICENSE-WHATWG".into(),
                to: "{out}/files/share/licenses/td-charset/LICENSE-WHATWG".into(),
                exec: false,
            },
            Step::validate_static_application(&declaration),
        ])
        .application(declaration)
        .application_launcher(launcher)
        .application_permissions(permissions)
        .checks(vec![RecipeCheck::new(
            r#"
echo ">> recipe-check mail: package the source-built static td-mail as the mail application without executing it"
: "${TD_RECIPE_EVAL:=$PWD/target/release/td-recipe-eval}"
exec "$TD_RECIPE_EVAL" check-run mail 1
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
    fn mail_is_one_static_window_application_without_a_terminal_or_a_bus_name() {
        let recipe = recipe();
        let declaration = recipe.application.as_ref().expect("declaration");
        assert_eq!(declaration.runtime(), "static-runtime");
        assert_eq!(declaration.entry(), APPLICATION_ENTRY);
        assert_eq!(declaration.alias(), None);
        // No editor: composing is in td-mail's window, so the package's
        // other programs are the credential helper and the link opener.
        assert_eq!(
            recipe.inputs,
            Some(vec![
                PROGRAM_RECIPE.into(),
                "td-secret".into(),
                OPENER.into(),
                "td-charset-notice".into()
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
        // The fetch grant, not the network: the keyfile below says which.
        assert!(!permissions.network());
        // No terminal: the client is a Wayland client of its own window.
        assert!(!permissions.terminal());
        assert_eq!(permissions.session_bus().count(), 0);
        assert_eq!(
            permissions.to_keyfile(),
            "format=2\n\n[Context]\nsockets=wayland;fetch\n\n[Resources]\nmemory-high=369098752\nmemory-max=436207616\npids-max=32\ncpu-max=50000 100000\n"
        );
        let steps = recipe.steps.as_ref().expect("steps");
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyFiles { files, dest }
                if files == &[format!("{{in:{PROGRAM_RECIPE}}}/bin/{PROGRAM}")]
                    && dest == "{out}/files/bin"
        )));
        for notice in ["td-unicode/LICENSE-UNICODE", "td-charset/LICENSE-WHATWG"] {
            assert!(steps.iter().any(|step| matches!(
                step, Step::CopyFile { file, to, exec: false }
                if file == &format!("{{in:td-charset-notice}}/share/licenses/{notice}")
                    && to == &format!("{{out}}/files/share/licenses/{notice}")
            )));
        }
        // The companion lands where the object index derives it from the
        // copied runtime, `lib/debug/files/bin/<program>.debug`, and the marker
        // at the root of that tree.
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyFiles { files, dest }
                if files == &[format!("{{in:{PROGRAM_RECIPE}}}/lib/debug/bin/{PROGRAM}.debug")]
                    && dest == "{out}/lib/debug/files/bin"
        )));
        assert!(steps.iter().any(|step| matches!(
            step,
            Step::CopyFiles { files, dest }
                if files == &[format!("{{in:{PROGRAM_RECIPE}}}/lib/debug/.td-assembly-exception")]
                    && dest == "{out}/lib/debug"
        )));
        assert!(
            !steps.iter().any(|step| matches!(
                step,
                Step::CopyFiles { files, .. } if files.iter().any(|f| f.contains("td-editor"))
            )),
            "no editor is packaged"
        );
        // One marker, td-mail's, stands for every runtime in the package:
        // the helper's boundary set must be td-mail's exactly.
        assert_eq!(
            td_engine::target_profile::output_assembly_exceptions("td-secret"),
            td_engine::target_profile::output_assembly_exceptions(PROGRAM_RECIPE)
        );
        // The opener ships beside the program, with its companion, and the
        // manifest names it as the browser, and, asking for td-web, as
        // Shift's other one.
        assert_eq!(
            declaration.environment().collect::<Vec<_>>(),
            [
                ("BROWSER", OPENER_ENTRY),
                ("OPENER", OPENER_ENTRY),
                ("OTHER_BROWSER", "/app/bin/td-open --with web"),
            ]
        );
        for (file, dest) in [
            (format!("{{in:{OPENER}}}/bin/{OPENER}"), "{out}/files/bin"),
            (
                format!("{{in:{OPENER}}}/lib/debug/bin/{OPENER}.debug"),
                "{out}/lib/debug/files/bin",
            ),
        ] {
            assert!(steps.iter().any(|step| matches!(
                step,
                Step::CopyFiles { files, dest: to } if files == &[file.clone()] && to == dest
            )));
        }
        assert_eq!(
            td_engine::target_profile::output_assembly_exceptions(OPENER),
            td_engine::target_profile::output_assembly_exceptions(PROGRAM_RECIPE)
        );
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
