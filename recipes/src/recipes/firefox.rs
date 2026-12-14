use crate::application::ApplicationDeclaration;
use crate::types::{Recipe, Step};
use td_engine::application_spec::dynamic_application_policy;
use td_engine::launcher::LauncherDeclaration;
use td_engine::permissions::{
    BusAccess, FilesystemAccess, PermissionPolicy, PermissionSocket, DEFAULT_CPU_PERIOD_USEC,
    DEFAULT_MEMORY_HIGH_BYTES, DEFAULT_PIDS_MAX,
};

/// The runtime policy the declaration names; td-app holds the fetched
/// runtime to it at admission.
const RUNTIME: &str = "freedesktop-platform-25-08";
const ENTRY: &str = "/app/bin/firefox";
/// The branch of the app ref it follows; the version itself floats with
/// Flathub (applications/updates.md#flathub-applications).
const VERSION: &str = "stable";

/// Flathub's Firefox, as a declaration alone: the package carries its
/// manifest, spec and launcher row, the spec names the app and runtime refs
/// in td-engine's Flathub table. Install and Check now fetch and validate
/// the app, Platform and driver (applications/updates.md#flathub-applications). No byte
/// of it is in the image, so the recipe has no source, no payload and no steps.
pub fn recipe() -> Recipe {
    let Ok(policy) = PermissionPolicy::new().with_dri() else {
        return invalid_recipe("devices");
    };
    declaration(policy)
}

/// The host smoke test uses a store runtime without a Flathub driver.
pub(super) fn store_fixture() -> Recipe {
    declaration(PermissionPolicy::new())
}

fn declaration(policy: PermissionPolicy) -> Recipe {
    if dynamic_application_policy("firefox", RUNTIME).is_none() {
        return invalid_recipe("dynamic-policy");
    }
    let Ok(declaration) = ApplicationDeclaration::new(RUNTIME, ENTRY)
        .and_then(|value| value.with_alias("org.mozilla.firefox"))
        .and_then(|value| value.with_environment("GTK_USE_PORTAL", "1"))
        .and_then(|value| value.with_environment("MOZ_DISABLE_AUTO_SAFE_MODE", "1"))
        .and_then(|value| value.with_environment("MOZ_ENABLE_WAYLAND", "1"))
    else {
        return invalid_recipe("declaration");
    };
    let Ok(launcher) =
        LauncherDeclaration::new("Firefox", &["firefox", "browser", "web", "internet"])
    else {
        return invalid_recipe("launcher");
    };
    let Ok(permissions) = policy
        .with_network()
        .and_then(|value| value.with_socket(PermissionSocket::Wayland))
        .and_then(|value| value.with_socket(PermissionSocket::PulseAudio))
        // The human's directories, `Downloads` among them, come from the
        // grant table (td-authd/DESIGN.md, "Workload grant table"),
        // published per launch; the policy declares none. Below: the files
        // the portal's OpenURI.OpenFile copies for Firefox to open, prepared
        // by td-authd's portal handoff (applications/portals.md).
        .and_then(|value| value.with_filesystem("~/Opened", FilesystemAccess::ReadOnly, false))
        .and_then(|value| value.with_session_bus("org.mozilla.firefox", BusAccess::Own))
        // The remote-control name appends an encoding of the profile; the
        // portal's OpenURI hands links to it (applications/portals.md).
        .and_then(|value| value.with_session_bus("org.mozilla.firefox.*", BusAccess::Own))
        // A quarter and 35% of the machine's memory, floored at 1 GiB and
        // 1.75 GiB; memory-max is also each process's RLIMIT_DATA. Why is in
        // applications/packages.md#the-firefox-deploy-tree-proof.
        .and_then(|value| value.with_memory_high_share(DEFAULT_MEMORY_HIGH_BYTES, 25))
        .and_then(|value| value.with_memory_max_share(1792 * 1024 * 1024, 35))
        .and_then(|value| value.with_pids_max(DEFAULT_PIDS_MAX))
        // Four CPUs of bandwidth; why is in
        // applications/packages.md#the-firefox-deploy-tree-proof.
        .and_then(|value| value.with_cpu_max(4 * DEFAULT_CPU_PERIOD_USEC, DEFAULT_CPU_PERIOD_USEC))
    else {
        return invalid_recipe("permissions");
    };
    Recipe::mesboot("firefox", VERSION)
        .steps(Vec::new())
        .application(declaration)
        .application_launcher(launcher)
        .application_permissions(permissions)
}

fn invalid_recipe(field: &str) -> Recipe {
    Recipe::mesboot("firefox", VERSION).steps(vec![Step::Require {
        paths: vec![format!("{{out}}/invalid-firefox-{field}")],
        exec: false,
    }])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_package_is_a_declaration_whose_refs_td_app_fetches() {
        let recipe = recipe();
        let source = td_engine::flathub_app::flathub_source("firefox").expect("declared");
        assert_eq!(recipe.flathub_runtime(), Some(source.runtime.exact_ref));
        assert_eq!(source.application, "app/org.mozilla.firefox/x86_64/stable");
        assert_eq!(source.runtime.name, RUNTIME);
        assert!(recipe.is_foreign());
        assert!(!recipe.is_foreign_source());
        assert_eq!(recipe.source_input, None);
        assert_eq!(recipe.payload_inputs, None);
        assert!(recipe.steps.as_deref().is_some_and(<[Step]>::is_empty));
        let declaration = recipe.application.as_ref().expect("declaration");
        assert_eq!(declaration.runtime(), RUNTIME);
        assert_eq!(declaration.entry(), ENTRY);
        assert_eq!(declaration.entry(), source.entry);
        assert_eq!(declaration.alias(), Some("org.mozilla.firefox"));
        assert_eq!(
            declaration.environment().collect::<Vec<_>>(),
            vec![
                ("GTK_USE_PORTAL", "1"),
                ("MOZ_DISABLE_AUTO_SAFE_MODE", "1"),
                ("MOZ_ENABLE_WAYLAND", "1"),
            ]
        );
        assert!(dynamic_application_policy("firefox", RUNTIME).is_some());
        let manifest = declaration
            .manifest(
                &recipe.name,
                &recipe.version,
                td_engine::application::ApplicationProvenance::Foreign,
            )
            .unwrap();
        let spec = td_engine::application_spec::ApplicationSpec::compile(
            &manifest,
            source.runtime.exact_ref,
            recipe.application_permissions.unwrap(),
        )
        .unwrap();
        assert!(spec.permissions().dri());
        assert_eq!(spec.source(), Some(source.application));
        assert!(spec
            .environment()
            .any(|row| row == ("LD_LIBRARY_PATH", "/app/lib:/app/lib/firefox")));
        let fixture = store_fixture().application_permissions.unwrap();
        assert_eq!(fixture.with_dri().unwrap(), *spec.permissions());
        assert!(spec
            .environment()
            .any(|row| row == ("LIBGL_ALWAYS_SOFTWARE", "1")));
        assert!(!spec
            .to_keyfile()
            .contains(td_engine::flathub_app::GL_LIBRARY_PATH));
    }

    #[test]
    fn policy_requests_conditional_dri_with_the_existing_desktop_and_resource_limits() {
        let policy = recipe()
            .application_permissions
            .expect("permission policy")
            .to_keyfile();
        assert_eq!(
            policy,
            "format=3\n\n[Context]\nshared=network\nsockets=wayland;pulseaudio\ndevices=dri\n\n[Filesystem]\n~/Opened=ro\n\n[Session Bus Policy]\norg.mozilla.firefox=own\norg.mozilla.firefox.*=own\n\n[Resources]\nmemory-high=1073741824 25%\nmemory-max=1879048192 35%\npids-max=1024\ncpu-max=400000 100000\n"
        );
    }

    /// The 2 GiB system test guest keeps the floors, so the hard cap stays
    /// below its RAM; a 32 GiB laptop gets a quarter and 35%.
    #[test]
    fn memory_resolves_to_the_floors_on_the_test_guest_and_scales_above() {
        const MIB: u64 = 1024 * 1024;
        let resources = recipe()
            .application_permissions
            .expect("permission policy")
            .resources()
            .complete_or_default()
            .expect("complete policy");
        let guest = 2048 * MIB;
        let (high, max) = resources.resolve_memory(Some(guest)).expect("guest");
        assert_eq!((high, max), (1024 * MIB, 1792 * MIB));
        assert!(max < guest);
        assert_eq!(
            resources.resolve_memory(Some(32 * 1024 * MIB)),
            Ok((8 * 1024 * MIB, 12_025_905_152))
        );
    }
}
