//! td-jail — td's application confinement boundary.
//!
//! Product applications are selected by an installed argv[0] name and the
//! immutable image index. The exact `td-jail` argv[0] also exposes an explicit
//! development-host launch when no product configuration is installed.
#![deny(unsafe_code)]

// td-alloc's fallible growth, mounted by path as direct-rustc consumers
// mount it (td-alloc/DESIGN.md).
#[allow(dead_code, reason = "td-jail formats its diagnostics through it")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-alloc/src/lib.rs")]
mod allocation;
#[allow(dead_code, reason = "shared immutable application policy")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-busd/src/app_policy.rs"
)]
mod app_policy;

mod authority;
mod bus;
mod cgroup;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-fs/src/device.rs")]
mod device;
mod firefox;
mod flathub;
#[allow(dead_code, reason = "td-app's half of the shared cache contract")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/flathub_app.rs"
)]
mod flathub_app;

#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-fido/src/hid_descriptor.rs"
)]
mod hid_descriptor;
#[allow(dead_code, reason = "shared PATH alias discovery and wire contract")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../engine/src/host_path.rs")]
mod host_path;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/ipc_namespace.rs"
)]
mod ipc_namespace;
mod key_feed;
mod liveness;
#[allow(dead_code)]
#[cfg_attr(test, allow(clippy::unwrap_used))]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/permissions.rs"
)]
mod permissions;
// The mountinfo derivation td-authd publishes grant views by.
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/mount_identity.rs"
)]
mod mount_identity;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-authd/src/primary_account.rs"
)]
mod primary_account;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/render_node.rs"
)]
mod render_node;
#[allow(dead_code, reason = "sandbox clients also encode the layout")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/sandbox_layout.rs"
)]
mod sandbox_layout;
mod seccomp;
#[allow(dead_code, reason = "td-seatd's half gives the node to the browsers")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-fido/shared/security_key.rs"
)]
mod security_key;
mod sys;
mod transition;
// The workload account ledger the application policy resolves uids from.
#[allow(dead_code, reason = "td-jail reads the ledger; td-firstboot seeds it")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/workload_accounts.rs"
)]
mod workload_accounts;
// The grant table's path validator and the view manifest td-authd writes.
#[allow(dead_code, reason = "td-jail reads the manifest; td-authd writes it")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/workload_grants.rs"
)]
mod workload_grants;
mod workspace;

use std::io::Write;
use std::process::ExitCode;

const RESERVED_LAUNCHER_NAMES: &[&str] = &["td-jail", "td-jail-reaper-probe"];

/// Text formatted into fallibly grown storage (td-alloc/DESIGN.md); a
/// refusal is `OutOfMemory`, an error that allocates nothing.
pub(crate) fn text_in(
    admission: &impl crate::allocation::Reservations,
    args: std::fmt::Arguments<'_>,
) -> std::io::Result<String> {
    allocation::format_in(admission, args).map_err(|_| std::io::ErrorKind::OutOfMemory.into())
}

/// A `kind` error carrying the formatted text, or `text_in`'s refusal.
pub(crate) fn error_in(
    admission: &impl crate::allocation::Reservations,
    kind: std::io::ErrorKind,
    args: std::fmt::Arguments<'_>,
) -> std::io::Error {
    match text_in(admission, args) {
        Ok(message) => std::io::Error::new(kind, message),
        Err(refused) => refused,
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum ApplicationLaunchKind {
    Product,
    Host,
    Workspace,
}

fn run() -> std::io::Result<()> {
    let mut arguments = std::env::args_os();
    let argv0 = arguments.next().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::InvalidInput, "argv[0] is missing")
    })?;
    let name = authority::application_name(&argv0)?;
    let mut arguments = arguments.peekable();
    if let Some(kind) = application_launch_kind(name, arguments.peek()) {
        if kind == ApplicationLaunchKind::Product {
            // Before any session, cgroup or cache exists: a shell's launch
            // under the wrong account is refused in one line.
            authority::require_application_account(name)?;
        }
        if kind == ApplicationLaunchKind::Workspace {
            // `--workspace LAUNCHER-PID SPEC [ARG...]`
            let arguments: Vec<std::ffi::OsString> = arguments.collect();
            transition::tie_workspace_to_launcher(arguments.get(1))?;
            return transition::spawn_application_session(argv0, arguments);
        }
        return transition::spawn_application_session(argv0, arguments);
    }
    let admission = allocation::Alloc::UNLIMITED;
    match transition::parse_mode(&admission, arguments)? {
        transition::Mode::ApplicationSession {
            parent,
            argv0,
            arguments,
        } => {
            transition::contain_application_session(parent)?;
            launch_selected_application(argv0, arguments.into_iter(), &admission)
        }
        transition::Mode::Probe => transition::probe_transition(),
        transition::Mode::ResourceProbe { application } => {
            transition::probe_resource_caps(&application)
        }
        transition::Mode::ApplicationFilterProbe {
            application,
            filter,
        } => transition::probe_application_filter(&application, filter),
        transition::Mode::ProcessTokenProbe { application, token } => {
            transition::probe_process_token(&application, &token)
        }
        transition::Mode::FirefoxGlProbe => transition::probe_firefox_gl(&admission),
        transition::Mode::FirefoxSupportProbe => transition::probe_firefox_support(),
        transition::Mode::FirefoxNetworkProbe => transition::probe_firefox_network(),
        transition::Mode::FirefoxSoakProbe => transition::probe_firefox_soak(),
        transition::Mode::FirefoxSeccompAuditProbe { firefox_pid } => {
            transition::probe_firefox_seccomp_audit(firefox_pid)
        }
        transition::Mode::FirefoxInputProbe { stage } => transition::probe_firefox_input(stage),
        transition::Mode::FirefoxDownloadProbe => transition::probe_firefox_download(),
        transition::Mode::WriteFilter(filter) => transition::write_filter(filter),
        transition::Mode::CgroupCleanupBootstrap { membership } => {
            transition::run_cgroup_cleanup_bootstrap(&membership)
        }
        transition::Mode::CgroupCleanupWatcher { membership } => {
            transition::run_cgroup_cleanup_watcher(&membership)
        }
        transition::Mode::Stage2 {
            token,
            identity,
            outside_identity,
            action,
        } => transition::run_stage2(token, identity, outside_identity, action),
        transition::Mode::ReaperChild => transition::run_reaper_child(),
        transition::Mode::ReaperOrphan => transition::run_reaper_orphan(),
        transition::Mode::SurvivorChild => transition::run_survivor_child(),
        transition::Mode::SurvivorOrphan => transition::run_survivor_orphan(),
        transition::Mode::KillReapsProbe => transition::probe_kill_reaps(),
        transition::Mode::KillReapsStage1 {
            expected_parent,
            instance,
        } => transition::run_kill_reaps_stage_1(expected_parent, &instance),
        transition::Mode::KillHoldChild => transition::run_kill_hold_child(),
    }
}

fn launch_selected_application<I>(
    argv0: std::ffi::OsString,
    arguments: I,
    admission: &allocation::Alloc,
) -> std::io::Result<()>
where
    I: Iterator<Item = std::ffi::OsString>,
{
    let name = authority::application_name(&argv0)?;
    let mut arguments = arguments.peekable();
    match application_launch_kind(name, arguments.peek()) {
        Some(ApplicationLaunchKind::Product) => transition::launch_application(
            admission,
            authority::resolve(admission, name, arguments)?,
        ),
        Some(ApplicationLaunchKind::Host) => {
            drop(arguments.next());
            let config = arguments.next().ok_or_else(host_usage_error)?;
            let application = arguments.next().ok_or_else(host_usage_error)?;
            transition::launch_application(
                admission,
                authority::resolve_host(admission, &config, &application, arguments)?,
            )
        }
        Some(ApplicationLaunchKind::Workspace) => {
            drop(arguments.next());
            // The launcher's pid, which the outer process was tied to.
            drop(arguments.next());
            let spec = arguments.next().ok_or_else(host_usage_error)?;
            transition::launch_workspace(
                admission,
                workspace::resolve(admission, &spec, arguments)?,
            )
        }
        None => Err(host_usage_error()),
    }
}

fn application_launch_kind(
    name: &str,
    first_argument: Option<&std::ffi::OsString>,
) -> Option<ApplicationLaunchKind> {
    if !RESERVED_LAUNCHER_NAMES.contains(&name) {
        return Some(ApplicationLaunchKind::Product);
    }
    if name == "td-jail"
        && first_argument.is_some_and(|argument| authority::is_host_argument(argument))
    {
        return Some(ApplicationLaunchKind::Host);
    }
    if name == "td-jail"
        && first_argument.is_some_and(|argument| workspace::is_workspace_argument(argument))
    {
        return Some(ApplicationLaunchKind::Workspace);
    }
    None
}

fn host_usage_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        "host usage: td-jail --host CONFIG APPLICATION [ARG ...] | td-jail --workspace LAUNCHER-PID SPEC [ARG ...]",
    )
}

/// One line to stderr in one write. `writeln!` and `eprintln!` write each format
/// fragment on its own, and td-jail's stderr can be the console itself, where
/// another writer's whole line then lands inside this one.
fn write_stderr_line(text: &str) -> std::io::Result<()> {
    std::io::stderr().write_all(format!("{text}\n").as_bytes())
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            let _ = write_stderr_line(&format!("td-jail: {error}"));
            ExitCode::from(transition::failure_code(&error))
        }
    }
}

// Spelled as the control-plane crates spell it, so a module they also
// compile names one guard.
#[cfg(test)]
use td_fs as test_temp;

#[cfg(test)]
mod confinement {
    #![allow(clippy::panic, clippy::unwrap_used)]

    use td_source_scan::strip_comments;

    const AUTHORITY: &str = include_str!("authority.rs");
    const BUS: &str = include_str!("bus.rs");
    const CGROUP: &str = include_str!("cgroup.rs");
    const FIREFOX: &str = include_str!("firefox.rs");
    const FLATHUB: &str = include_str!("flathub.rs");
    const KEY_FEED: &str = include_str!("key_feed.rs");
    const LIVENESS: &str = include_str!("liveness.rs");
    const MAIN: &str = include_str!("main.rs");
    const PERMISSIONS: &str = include_str!("../../engine/src/permissions.rs");
    const PRIMARY_ACCOUNT: &str = include_str!("../../td-authd/src/primary_account.rs");
    const SECCOMP: &str = include_str!("seccomp.rs");
    const SYS: &str = include_str!("sys.rs");
    const TRANSITION: &str = include_str!("transition.rs");

    const WORKSPACE: &str = include_str!("workspace.rs");

    #[test]
    fn a_stderr_line_is_one_write() {
        for (name, source) in [
            ("authority.rs", AUTHORITY),
            ("bus.rs", BUS),
            ("cgroup.rs", CGROUP),
            ("firefox.rs", FIREFOX),
            ("flathub.rs", FLATHUB),
            ("key_feed.rs", KEY_FEED),
            ("liveness.rs", LIVENESS),
            ("main.rs", MAIN),
            ("seccomp.rs", SECCOMP),
            ("sys.rs", SYS),
            ("transition.rs", TRANSITION),
            ("workspace.rs", WORKSPACE),
        ] {
            // Whitespace out, since rustfmt breaks a long call across lines.
            let shipped: String = strip_comments(source.split("mod tests").next().unwrap())
                .split_whitespace()
                .collect();
            // The helper; transition.rs passing the descriptor on, and stage
            // 2's one byte to stage 1.
            let handles = match name {
                "main.rs" => 1,
                "transition.rs" => 2,
                _ => 0,
            };
            assert_eq!(shipped.matches("stderr()").count(), handles, "{name}");
            assert!(!shipped.contains("eprint"), "{name}");
        }
    }

    /// The cache path (applications/updates.md#flathub-applications) adds one program td-jail runs:
    /// td-app, by its full path, with nothing of td-jail's environment, and
    /// the generation it binds stays locked for the launch.
    #[test]
    fn the_cache_path_runs_only_td_app_and_holds_its_generation() {
        let shipped = strip_comments(FLATHUB.split_once("#[cfg(test)]").unwrap().0);
        assert!(!shipped.contains("unsafe"));
        assert!(!shipped.contains("sys::"));
        assert_eq!(shipped.matches("Command::new(").count(), 1);
        assert!(shipped.contains("Command::new(TD_APP)"));
        assert!(shipped.contains("const TD_APP: &str = \"/bin/td-app\";"));
        assert_eq!(shipped.matches(".env_clear()").count(), 1);
        assert!(shipped.contains("file.lock_shared()?;"));
        let authority = strip_comments(AUTHORITY.split_once("#[cfg(test)]\nmod tests").unwrap().0);
        assert!(authority.contains("generation: generation.holds(),"));
        assert!(authority.contains("Some(crate::flathub::hold_gl(driver, runtime)?)"));
        assert!(authority.contains("runtime_files,\n        gl,\n        ca_bundle:"));
        let transition = strip_comments(TRANSITION.split_once("mod tests").unwrap().0);
        let compact_body = |source: &str, function: &str| -> String {
            source
                .split_once(function)
                .unwrap()
                .1
                .split_once("\n}")
                .unwrap()
                .0
                .split_whitespace()
                .collect()
        };
        let resolve = compact_body(&authority, "fn resolve_with_config");
        assert!(resolve.contains(
            "ifgl.is_some(){apply_gl_profile(admission,&mutenvironment,&mutspec.loader_library_path)?;}"
        ));
        let stage2 = compact_body(&transition, "fn run_stage2(");
        assert!(stage2.contains("Stage2Action::Launch(launch)=>launch.render.as_ref(),"));
        let parse = compact_body(&transition, "fn parse_stage2_action");
        assert!(parse.contains("letmutrender=ifloader_library_path.as_deref()==Some(crate::flathub_app::FIREFOX_GL_LIBRARY_PATH)"));
        assert!(parse.contains("entry!=\"/app/bin/td-web\"||application_filter!=authority::ApplicationFilter::Web||cgroup_membership==NO_CGROUP_MEMBERSHIP||loader_library_path.is_some()||runtime_aliases||terminal"));
        assert!(stage2.contains("launch.render.as_ref().is_some_and(|view|view.slot.is_none())"));
        assert!(parse.contains("Some(RenderView::parse(word()?,word()?)?)"));
        let readback = compact_body(&transition, "fn require_mount_plan(");
        assert!(readback.contains("letgl=render.is_some_and(|v|v.slot.is_some());"));
        assert!(readback.contains("SysfsStep::Verify(&mountinfo)"));
        assert!(readback.contains("iflive_keys{require_names(\"/sys/class\",&[\"hidraw\"])?;require_names(\"/sys/class/hidraw\",&[])?;"));
        assert!(readback
            .contains("require_device_mount_counts(&mountinfo,render.is_some(),gl,live_keys)?"));
        let start = compact_body(&transition, "fn launch_application(");
        let before = |body: &str, steps: &[&str]| {
            let mut rest = body;
            for step in steps {
                rest = rest
                    .split_once(step)
                    .unwrap_or_else(|| panic!("missing or out of order: {step}"))
                    .1;
            }
        };
        let eligibility = compact_body(&authority, "fn require_firefox_probe(");
        assert!(eligibility.contains("status_id(&status,\"Gid:\")?!=uid"));
        assert!(eligibility.contains(
            "read_application_spec(\"firefox\",&target_config()?)?;if!spec.permissions.dri()"
        ));
        before(&resolve, &[
            "let(render_probe,driver)=ifconfig.host_mode{(None,None)}else{letprobe=env::var_os(crate::workload_accounts::RENDER_PROBE_ENV);",
            "render_driver(&spec,outside_identity,&status,probe.as_deref())?;(probe,driver)};",
            "resolve_trees(name,&package,&spec,&config,outside_identity.0,driver)?",
            "Ok(LaunchPlan{name:name.to_string(),web_render:!config.host_mode&&spec.web_render(),render_probe,",
        ]);
        assert!(eligibility.contains("require_application_account(\"firefox\")?;"));
        assert!(eligibility.contains(
            "!crate::workload_accounts::application_groups_match(&status,uid,false,false)"
        ));
        let leases = compact_body(&shipped, "fn probe_firefox_gl(");
        assert!(leases.ends_with("letplatform=hold_store_current(&runtime_store(driver.platform))?;letgl=hold_gl(driver,&platform.generation)?;Ok((platform,gl))"));
        let bind = compact_body(&transition, "impl RenderBind {");
        assert!(bind.contains("require_render_owner(meta.uid(),meta.gid())?;Ok(bind)"));
        before(
            &compact_body(&transition, "fn probe_firefox_gl("),
            &[
                "authority::require_firefox_probe()?;",
                "RenderBind::acquire(admission)?;",
                "crate::flathub::probe_firefox_gl()?;",
                "render.check_node(\"\")?;",
                "require_render_owner(node.uid(),node.gid())?;",
                "stdout.write_all(snapshot.as_bytes())?;stdout.flush()",
            ],
        );
        before(
            &start,
            &[
                "application.gl.as_ref().map(|_|RenderBind::acquire(admission)).transpose()?",
                "require_render_owner(node.uid(),node.gid())?",
                "Some(render_snapshot(&mutstorage,&node,&application.runtime_files,&gl.files",
                "require_render_match(application.render_probe.as_deref(),current)?;",
                "ManagedCgroup::create(",
                "crate::bus::register(",
                "sys::unshare_namespaces(",
                "prepare_mount_plan(",
                "Some(&application),live_keys,render.as_ref(),",
                "stage2_launch_arguments(",
                "render:render.as_ref().map(|bind|&bind.view)",
            ],
        );
        let plan = compact_body(&transition, "fn prepare_mount_plan(");
        before(
            &plan,
            &[
                "ifrender.is_some_and(|bind|bind.view.slot.is_some())!=application.is_some_and(|plan|plan.gl.is_some())",
                "render.is_some_and(|bind|bind.view.slot.is_none())&&!application.is_some_and(|plan|plan.web_render)",
                "bind.check_node(\"\")?",
                "prepare_base_mounts(",
                "bind.check_node(NEW_ROOT)?",
                "SysfsStep::Mount(bind.node.pci())",
                "SysfsStep::Sources(bind.node.pci(),&mountinfo)",
            ],
        );
        let devices = compact_body(&transition, "fn require_devices(");
        assert!(devices.contains("require_drm_dir(\"/dev/dri\",&[view.leaf()?])?"));
        let base = compact_body(&transition, "fn require_base_plan(");
        assert!(base.contains("name.starts_with(\"dri/\").then_some(\"devtmpfs\")"));
        assert!(base.contains(".and_then(|value|value.strip_prefix('/'))!=Some(name)"));
        for body in [
            "fn prepare_workspace_mount_plan(",
            "fn require_workspace_mount_plan(",
        ] {
            assert!(compact_body(&transition, body).contains("render:None"));
        }
        for mount in ["GL_ROOT", "GL_DEFAULT"] {
            assert!(readback.contains(&format!(
                "require_read_only_mount(crate::flathub_app::{mount},token)?;"
            )));
        }
        for required in [
            ".chain(application.gl.iter().map(|gl| &gl.hold))",
            ".chain(generation_descriptors)",
            "mount_gl(admission, &gl.files)?",
            "require_bind_source(&mountinfo, &gl.files, Path::new(&target))?",
            "require_gl_mounts(&mountinfo, gl)?",
            "gl_links(&admission, crate::flathub_app::GL_ROOT, false)?",
        ] {
            assert!(transition.contains(required), "{required}");
        }
        assert!(authority.contains("        generation,\n    })"));
        // No grant reaches the cache a later launch binds.
        assert!(authority.contains("canonical_candidate(&state.real_home.join(\".td\"))?,"));
    }

    #[test]
    fn unsafe_is_confined_to_one_syscall_instruction() {
        let shipped_main = MAIN.split_once("#[cfg(test)]").unwrap().0;
        assert!(shipped_main.contains("#![deny(unsafe_code)]"));
        assert_eq!(SYS.matches("#[allow(unsafe_code)]").count(), 1);
        assert_eq!(SYS.matches("unsafe {").count(), 1);
        assert_eq!(shipped_main.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(AUTHORITY.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(AUTHORITY.matches("unsafe {").count(), 0);
        // The bus client reaches its socket through `std`, so it names no
        // syscall of its own and adds nothing to UNSAFE.md, td-jail.
        assert_eq!(BUS.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(BUS.matches("unsafe {").count(), 0);
        assert_eq!(CGROUP.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(CGROUP.matches("unsafe {").count(), 0);
        assert_eq!(FIREFOX.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(FIREFOX.matches("unsafe {").count(), 0);
        assert_eq!(PERMISSIONS.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(PERMISSIONS.matches("unsafe {").count(), 0);
        assert!(!PRIMARY_ACCOUNT.contains("unsafe"));
        assert_eq!(SECCOMP.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(SECCOMP.matches("unsafe {").count(), 0);
        assert_eq!(TRANSITION.matches("#[allow(unsafe_code)]").count(), 0);
        assert_eq!(TRANSITION.matches("unsafe {").count(), 0);
        assert!(!WORKSPACE.contains("unsafe"));
        assert!(!WORKSPACE.contains("sys::"));
        // Shared readers and parsers run no programs. Include each once.
        for (name, shared) in [
            ("device.rs", include_str!("../../td-fs/src/device.rs")),
            (
                "app_policy.rs",
                include_str!("../../td-busd/src/app_policy.rs"),
            ),
            (
                "workload_accounts.rs",
                include_str!("../../engine/src/workload_accounts.rs"),
            ),
            (
                "workload_grants.rs",
                include_str!("../../engine/src/workload_grants.rs"),
            ),
            (
                "mount_identity.rs",
                include_str!("../../engine/src/mount_identity.rs"),
            ),
            (
                "render_node.rs",
                include_str!("../../engine/src/render_node.rs"),
            ),
        ] {
            for forbidden in ["unsafe", "Command", "std::process", "#[path", "include!"] {
                assert!(!shared.contains(forbidden), "{name}: {forbidden}");
            }
            if name == "device.rs" {
                assert_eq!(
                    shipped_main
                        .matches("path = \"../../td-fs/src/device.rs\")]\nmod device;")
                        .count(),
                    1
                );
                continue;
            }
            assert_eq!(
                shipped_main
                    .matches(&format!(
                        "    path = \"../../{}/src/{name}\"\n)]\nmod ",
                        if name == "app_policy.rs" {
                            "td-busd"
                        } else {
                            "engine"
                        }
                    ))
                    .count(),
                1,
                "{name}"
            );
        }
    }

    /// The image compiler pins the literal (the td-jail recipe's tests);
    /// td-sandbox and td-agent read the shared copy.
    #[test]
    fn the_product_configuration_path_is_the_shared_one() {
        assert_eq!(
            crate::authority::CONFIG_PATH,
            crate::flathub_app::PRODUCT_CONFIG
        );
    }

    #[test]
    fn host_mode_is_explicit_and_absent_from_the_product_configuration() {
        let shipped_main = MAIN.split_once("#[cfg(test)]").unwrap().0;
        assert!(shipped_main.contains("if name == \"td-jail\""));
        assert!(shipped_main.contains("authority::is_host_argument(argument)"));
        assert!(AUTHORITY.contains("match fs::symlink_metadata(CONFIG_PATH)"));
        assert!(AUTHORITY.contains(
            "host mode is unavailable when the product application configuration is installed"
        ));
    }

    /// A by-name launch is refused under any account but the one assigned
    /// its name before the outer launcher spawns the session, and again
    /// before stage 1 reads the configuration.
    #[test]
    fn the_application_account_is_required_before_any_session_or_config() {
        let shipped_main = strip_comments(MAIN.split_once("#[cfg(test)]").unwrap().0);
        let run = shipped_main
            .split_once("fn run() -> std::io::Result<()> {")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap();
        let product = run
            .find("if kind == ApplicationLaunchKind::Product {")
            .unwrap();
        let check = run
            .find("authority::require_application_account(name)?;")
            .unwrap();
        assert!(product < check && check < run.find("spawn_application_session").unwrap());
        assert_eq!(run.matches("require_application_account").count(), 1);
        let authority = strip_comments(AUTHORITY.split_once("#[cfg(test)]").unwrap().0);
        let resolve = authority
            .split_once("pub(crate) fn resolve<I>(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap();
        let check = resolve.find("require_application_account(name)?;").unwrap();
        assert!(check < resolve.find("target_config()").unwrap());
        assert!(authority.contains("    application_account(owner, name, policy)?;\n"));
    }

    /// The workspace kind (applications/jail.md) is selected only by the exact
    /// `td-jail --workspace`, is refused where the product configuration is
    /// installed to every identity but a sandbox's or
    /// workspace's ledger account, before its spec is read, and ties the
    /// outer process to its launcher before anything else; its stage 2
    /// reads its plan back, then confines, then starts the entry on the
    /// channel.
    #[test]
    fn the_workspace_kind_is_a_hosts_or_tds_accounts_tied_and_ordered() {
        let shipped_main = MAIN.split_once("#[cfg(test)]").unwrap().0;
        assert!(shipped_main.contains(
            "first_argument.is_some_and(|argument| workspace::is_workspace_argument(argument))"
        ));
        assert!(shipped_main.contains(
            "if kind == ApplicationLaunchKind::Workspace {\n            // `--workspace LAUNCHER-PID SPEC [ARG...]`\n            let arguments: Vec<std::ffi::OsString> = arguments.collect();\n            transition::tie_workspace_to_launcher(arguments.get(1))?;\n            return transition::spawn_application_session(argv0, arguments);"
        ));
        // On td, only the ledger's sandbox and workspace
        // accounts': the product configuration refuses every other
        // identity, before the spec is read, whose owner the caller's
        // class decides.
        assert!(WORKSPACE.contains("const TD_ACCOUNT_UID: u32 = 1000;"));
        assert!(WORKSPACE.contains("const UID_MAP: &str = \"/proc/self/uid_map\";"));
        assert!(WORKSPACE.contains("Ok(fields == [\"0\", \"0\", \"4294967295\"])"));
        let resolve = WORKSPACE
            .split_once("pub(crate) fn resolve<I>(")
            .and_then(|(_, rest)| rest.split_once("\n}\n"))
            .map(|(body, _)| body)
            .unwrap();
        let account = resolve
            .find("let caller = require_account(\n        admission,\n        (uid, gid),\n        Path::new(UID_MAP),\n        Path::new(authority::CONFIG_PATH),\n        crate::workload_accounts::load,\n    )?;")
            .unwrap();
        assert!(
            account
                < resolve
                    .find("read_spec(admission, spec_path, uid, caller)?")
                    .unwrap()
        );
        assert!(WORKSPACE.contains(
            "    let initial = initial_user_namespace(uid_map)?;\n    if WORKLOAD_UIDS.contains(&uid) && initial && configuration_installed(admission, config)? {\n"
        ));
        let admission = WORKSPACE
            .split_once("fn require_account(\n")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(!admission.contains("TD_ACCOUNT_UID"));
        assert!(
            admission
                .find("authority::require_no_configuration_at(")
                .unwrap()
                < admission.find("Ok(Caller::Host)").unwrap()
        );
        assert!(
            WORKSPACE.contains("    authority::require_no_configuration_at(\n        config,\n")
        );
        // A ledger caller's spec is root's, its home its own, its grants
        // its manifest's views, and its channel the intake's connection.
        assert!(WORKSPACE.contains(
            "        Caller::Account(_) if account_spec_path(path, uid) => read_spec_of(admission, path, 0, true),\n"
        ));
        assert!(WORKSPACE
            .contains("        Caller::Host => read_spec_of(admission, path, uid, false),\n"));
        assert!(resolve.contains("        require_account_spec(admission, &spec, kind, uid)?;\n"));
        assert!(resolve.contains("        let views = authority::workspace_views(\n            admission,\n            &mountinfo,\n            uid,\n            kind,\n"));
        // A workspace examines and binds the views its lines name; a
        // sandbox, all.
        assert!(resolve.contains(
            "            &|target| kind != Kind::Workspace || spec.names_directory(target),\n"
        ));
        assert!(resolve.contains("            Kind::Workspace => select_views(\n"));
        assert!(resolve
            .contains("            Kind::Sandbox | Kind::Application => spec.views = views,\n"));
        assert!(resolve.contains("    plan.intake = matches!(caller, Caller::Account(_));\n"));
        assert!(AUTHORITY.contains(
            "pub(crate) fn require_no_configuration_at(path: &Path, what: &str) -> io::Result<()> {\n    match fs::symlink_metadata(path) {"
        ));
        let tie = TRANSITION
            .split_once("pub fn tie_workspace_to_launcher(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        let at = |body: &str, needle: &str| {
            body.find(needle)
                .unwrap_or_else(|| panic!("workspace path no longer contains {needle}"))
        };
        assert!(
            at(tie, "parse_launcher(launcher)?") < at(tie, "sys::set_parent_death_signal()?;")
                && at(tie, "sys::set_parent_death_signal()?;") < at(tie, "require_direct_parent(")
        );
        let launch = TRANSITION
            .split_once("pub fn launch_workspace(")
            .unwrap()
            .1
            .split_once("\nfn stage2_workspace_arguments(")
            .unwrap()
            .0;
        assert!(
            at(launch, "require_workspace_channel(plan.intake)?;")
                < at(launch, "sys::unshare_namespaces(!plan.shared_network)")
                && at(launch, "sys::bring_up_loopback()")
                    < at(
                        launch,
                        "close_inherited_descriptors(runtime_hold.as_slice())?;"
                    )
                && at(
                    launch,
                    "close_inherited_descriptors(runtime_hold.as_slice())?;"
                ) < at(
                    launch,
                    "prepare_workspace_mount_plan(admission, &plan, inside_identity)?;"
                )
                && at(launch, "prepare_capability_bridge()?;") < at(launch, "command.spawn()?")
                && at(launch, "require_child_pid_namespace_changed(")
                    < at(launch, "proof_writer.write_all(&token)")
        );
        // The sweep keeps the runtime's lease, and only it: the plan's
        // runtime outlives the launch's last use of it, so stage 1 holds
        // it until the entry ends.
        assert!(
            at(
                launch,
                ".map(|runtime| u32::try_from(runtime.hold.as_raw_fd()))"
            ) < at(
                launch,
                "close_inherited_descriptors(runtime_hold.as_slice())?;"
            )
        );
        assert_eq!(launch.matches("close_inherited_descriptors(").count(), 1);
        // The lease is the plan's: the plan, which `launch_workspace` owns,
        // is only borrowed until the entry ends, never moved, dropped or
        // taken apart before `child.wait()`.
        assert!(at(launch, "let status = child.wait()?;") > at(launch, "command.spawn()?"));
        for moved in [
            "drop(plan",
            "plan.runtime.take()",
            "plan.runtime = ",
            "let WorkspacePlan",
            "mem::take(",
            "mem::replace(",
            "(plan)",
            "(plan,",
            ", plan)",
            ", plan,",
            "= plan;",
        ] {
            assert!(!launch.contains(moved), "launch_workspace: {moved}");
        }
        let stage2 = TRANSITION
            .split_once("fn run_stage2_workspace(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(
            at(
                stage2,
                "require_workspace_mount_plan(&admission, plan, token)?;"
            ) < at(stage2, "clear_and_require_empty_capabilities()?;")
                && at(stage2, "clear_and_require_empty_capabilities()?;")
                    < at(
                        stage2,
                        "install_workspace_seccomp_filter(plan.development)?;"
                    )
                && at(
                    stage2,
                    "install_workspace_seccomp_filter(plan.development)?;"
                ) < at(stage2, "sys::set_dumpable(false)?;")
                && at(stage2, "sys::set_dumpable(false)?;")
                    < at(stage2, "start_stage1_liveness_watcher()?;")
                && at(stage2, "start_stage1_liveness_watcher()?;") < at(stage2, "command.spawn()")
        );
        // The channel is the entry's input and output; nothing else reaches it.
        assert!(stage2.contains(".stdin(Stdio::from(channel.as_fd().try_clone_to_owned()?))"));
        assert!(stage2.contains(".stdout(Stdio::from(channel.as_fd().try_clone_to_owned()?))"));
        assert!(stage2
            .contains(".stderr(Stdio::from(\n            OpenOptions::new().write(true).open(\"/dev/null\")?,\n        ))"));
        // Stage 2 checks its channel before it builds anything.
        let run = TRANSITION.split_once("pub fn run_stage2(").unwrap().1;
        assert!(
            at(run, "require_stage2_channel()?;") < at(run, "enter_mount_plan()?;")
                && at(run, "enter_mount_plan()?;")
                    < at(
                        run,
                        "return run_stage2_workspace(&plan, &mount_probe_token, identity);"
                    )
        );
        assert!(TRANSITION.contains(
            "fn install_workspace_seccomp_filter(development: bool) -> io::Result<()> {\n    let program = if development {\n        seccomp::development_program()?"
        ));
        // A spec's runtime comes from td's compiled configuration and store
        // alone: the launch builds no other source.
        let shipped = WORKSPACE.split("#[cfg(test)]").next().unwrap();
        assert!(
            shipped.contains("plan.runtime = Some(spec_runtime(runtime, &td_runtime_source())?);")
        );
        assert_eq!(shipped.matches("RuntimeSource {").count(), 1);
        assert_eq!(shipped.matches("spec_runtime(").count(), 2);
        // Nothing else holds a workspace runtime or builds a source: the
        // definition and the one call above are the only shipped uses.
        let shipped_flathub = FLATHUB.split("#[cfg(test)]").next().unwrap();
        assert_eq!(
            shipped_flathub.matches("hold_workspace_runtime(").count(),
            1
        );
        assert_eq!(shipped.matches("hold_workspace_runtime(").count(), 1);
        for other in [
            AUTHORITY,
            TRANSITION,
            MAIN.split("#[cfg(test)]").next().unwrap(),
        ] {
            assert!(!other.contains("hold_workspace_runtime("));
            assert!(!other.contains("RuntimeSource {"));
        }
        assert!(FLATHUB.contains(
            "pub(crate) const WORKSPACE_RUNTIME_STORE: (&str, u32) = (RUNTIME_STORE, RUNTIME_UID);"
        ));
        // A runtime is bound by the application kind's one mount, with the
        // workspace's own aliases, and read back by its one check.
        assert_eq!(TRANSITION.matches("mount_runtime_tree(").count(), 3);
        assert!(
            TRANSITION.contains("mount_runtime_tree(&runtime.files, WORKSPACE_RUNTIME_ALIASES)?;")
        );
        assert_eq!(TRANSITION.matches("require_runtime_tree(").count(), 3);
        assert!(TRANSITION
            .contains("require_runtime_tree(&mountinfo, token, WORKSPACE_RUNTIME_ALIASES)?;"));
    }

    /// applications/bus.md's two-phase registration is an ORDERING, and no type expresses it.
    ///
    /// Both halves are load-bearing and both fail quietly if moved:
    ///
    /// Phase one must precede the SPAWN, so that the pending registration
    /// exists before anything inside the jail can connect. applications/bus.md puts it before
    /// the `unshare` too, which is the cheap half: a refused registration then
    /// costs no namespaces, no mounts and no child to reap.
    ///
    /// A draft of this comment claimed the broker would otherwise record a pid
    /// it could not see. That is false — `unshare(CLONE_NEWPID)` does not move
    /// the caller and stage 1 keeps the old root — and the assertion is kept
    /// for the reasons above rather than the reason first given for it.
    ///
    /// Phase two must run before the write that releases stage 2, because that
    /// write is what lets the application run. `Command::spawn` has already
    /// returned by then, so completing afterwards leaves a window in which the
    /// application can connect while its registration is still pending. The
    /// broker fixes identity at accept, so such a connection stays wrong for
    /// its whole life however fast the completion then lands. Moved, this is a
    /// race that passes every test on an unloaded machine.
    ///
    /// A failed completion must kill the jail. An application the broker has
    /// no record of resolves `Unconfined` — full portal access for the one
    /// process on the system that is certainly confined.
    #[test]
    fn the_registration_brackets_the_launch() {
        let body = TRANSITION
            .split_once("pub fn launch_application")
            .unwrap()
            .1
            .split_once("fn read_launch_diagnostic")
            .unwrap()
            .0;
        // Comments are STRIPPED before anything is looked for. A draft of this
        // test searched the raw text, so commenting a line out — the ordinary
        // way somebody debugs a launch — left every assertion passing while
        // the behaviour was gone.
        //
        // BLOCK comments are stripped first, and a draft handled only line
        // comments. A reviewer wrapped phase two in `/* */` — the ordinary way
        // to comment out a multi-line block, and phase two is a multi-line
        // block — and every test stayed green while the jail released an
        // application it had never registered.
        let launch = strip_comments(body);
        let at = |needle: &str| {
            launch
                .find(needle)
                .unwrap_or_else(|| panic!("launch_application no longer contains {needle}"))
        };
        // The GRANT reaches the wire, in the FIELD that carries it. A
        // reviewer replaced `&application.owned_names` with `&[]` and the
        // whole `td-jail` suite stayed green: `launch_application` needs
        // namespaces, so no unit test reaches this call, and the td-vmm gate
        // that would is unrun here. That makes it the same class of rule as
        // the orderings below — real, untestable at runtime, and stated in
        // the source or nowhere.
        //
        // A second reviewer then defeated the first version of this
        // assertion, which looked for `&application.owned_names` anywhere: at
        // the time `register` took two adjacent `&[String]`, so SWAPPING them
        // left the substring present, sent the broker an empty own-set, and
        // recorded the granted names as predeclared services instead.
        // `register` takes a `Registration` now, so the swap has to be
        // written into a named field rather than slipped past a positional
        // list, and this pins that field.
        // The whole call, as one span. Pinning the two fields separately was
        // defeated the same way the plan pin was: build the `Registration`
        // into a `let mut request`, overwrite `request.owned = &[]`, pass
        // `request`. Both field substrings survived and the wire carried no
        // grant. A literal that is the ARGUMENT has nowhere to be edited
        // between construction and the call.
        assert!(
            launch.contains("outside_identity.uid,\n        crate::bus::Registration {"),
            "the registration is no longer built as the argument of the call \
             that sends it, so there is a window in which its own-set can be \
             emptied after this test has seen it"
        );
        assert!(
            launch.contains("owned: &application.owned_names,"),
            "the launch no longer sends the permission file's own-set to the \
             broker as its own-set, so a sandboxed application may hold no name"
        );
        assert!(
            launch.contains("services: &[],"),
            "the launch predeclares services now, which is a change applications/bus.md has to \
             carry rather than a slip in the argument this test is about"
        );
        assert_eq!(
            launch.matches("owned").count(),
            2,
            "`owned` is named somewhere else on the launch path, so the field \
             this test pins is not necessarily what reaches the broker"
        );
        assert!(
            at("bus::require_accepting_endpoint(") < at("ManagedCgroup::create("),
            "Pulse authority liveness is no longer proved before launch-side \
             resources and namespaces are created"
        );
        assert!(at("ManagedCgroup::create(") < at("bus::register("));
        assert!(at("bus::register(") < at("sys::unshare_namespaces("));
        assert!(at("bus::register(") < at("close_inherited_descriptors("));
        assert!(at("bus::complete(") < at("proof_writer.write_all(&token)"));
        // The spawn is anchored too, and not because applications/bus.md asks for it. Without
        // it the three assertions above hold while `command.spawn()` sits
        // ABOVE the unshare — every string still in order, and the child in
        // the host's namespaces. The sandbox would be gone and this test would
        // be green.
        assert!(at("sys::unshare_namespaces(") < at("command.spawn()"));
        assert!(at("command.spawn()") < at("bus::complete("));
        assert!(at("install_launch_identity_maps(") < at("bus::complete("));
        assert!(at("ManagedCgroup::create(") < at("sys::unshare_namespaces("));
        assert!(at("application_cgroup.attach(child.id())") < at("bus::complete("));
        assert!(at("application_cgroup.attach(child.id())") < at("proof_writer.write_all(&token)"));

        assert!(launch.contains(
            "crate::bus::complete(\n            &application.bus_socket,\n            inside_identity.uid,"
        ));
        let refused = launch
            .split_once("bus::complete(")
            .unwrap()
            .1
            .split_once("proof_writer.write_all(&token)")
            .unwrap()
            .0;
        // All three, because killing is not the property — not releasing is.
        // A refactor that killed the child, wrote the proof anyway and then
        // returned the stored error would satisfy a `child.kill()` check on
        // its own, and would have released a jail the broker has no record of.
        assert!(
            refused.contains("child.kill()"),
            "a refused completion no longer kills the jail it opened"
        );
        assert!(
            refused.contains("child.wait()"),
            "a refused completion no longer reaps the jail it killed"
        );
        assert!(
            refused.contains("return Err("),
            "a refused completion no longer stops the launch, so the proof \
             write below it now runs and releases an unregistered jail"
        );
    }

    /// The plan's own-set is the permission file's, not an empty list.
    ///
    /// The companion to the `&application.owned_names` assertion above, at the
    /// other end of the same hop. `resolve` reads a real config, a real spec
    /// and a real store, so no unit test builds a `LaunchPlan` — a reviewer
    /// replaced this assignment with `Vec::new()` and all 111 `td-jail` tests
    /// passed while every application launched owning nothing.
    ///
    /// `granted_bus_names` itself IS unit-tested, which is exactly what makes
    /// this necessary rather than redundant: the rule is pinned and the wire
    /// to it was not, so the mutation that survived was not in the rule.
    #[test]
    fn a_launch_plan_carries_the_permission_files_own_entries() {
        let resolve = strip_comments(AUTHORITY)
            .split_once("pub(crate) fn resolve")
            .unwrap()
            .1
            .split_once("pub(crate) fn resolve_resource_limits")
            .unwrap()
            .0
            .to_string();
        // The FIELD, initialised in place. Two earlier versions of this
        // assertion were defeated in review. The first looked for
        // `granted_bus_names(` anywhere in `resolve`, which a mutation
        // satisfies by calling it and discarding the result. The second
        // looked for the binding `let owned_names = granted_bus_names(…);`,
        // which a reviewer satisfied by leaving it in place and shadowing it
        // on the next line with `let owned_names = Vec::new();`. Both kept
        // every pinned substring and gave every launch an empty own-set.
        //
        // `resolve` now builds the field inside the struct literal, so there
        // is no binding to shadow and the pinned text is the assignment
        // itself. A determined rewrite can still defeat a substring — this
        // bounds spellings, not semantics — but the cheap accident it exists
        // to catch no longer has a shape.
        assert!(
            resolve.contains("owned_names: granted_bus_names(&spec.permissions),"),
            "a launch plan no longer takes its own-set from the permission \
             file, so an application may hold no name whatever its file says"
        );
        // Built in place AND never touched again. A reviewer defeated the
        // assertion above by keeping it word for word and then emptying the
        // field: bind the literal to `let mut plan`, `plan.owned_names.
        // clear()`, return `plan`. Every pinned substring survived and every
        // launch got an empty grant. One mention is the difference between
        // "the plan takes its own-set from the file" and "the plan mentions
        // taking its own-set from the file".
        assert_eq!(
            resolve.matches("owned_names").count(),
            1,
            "`owned_names` is named more than once while resolving a plan, so \
             the field this test pins is not necessarily the value that \
             survives to the caller"
        );
        assert!(
            resolve.contains("Ok(LaunchPlan {"),
            "the plan is no longer returned as the literal this test pins, so \
             there is a window between building it and handing it back"
        );
    }

    #[test]
    fn a_launch_plan_derives_network_isolation_from_the_permission_file() {
        let resolve = strip_comments(AUTHORITY)
            .split_once("pub(crate) fn resolve")
            .unwrap()
            .1
            .split_once("pub(crate) fn resolve_resource_limits")
            .unwrap()
            .0
            .to_string();
        assert!(resolve.contains("let isolate_network = !spec.permissions.network();"));
        assert_eq!(resolve.matches("let isolate_network =").count(), 1);
        assert!(resolve.contains("isolate_network,"));
        assert!(resolve.contains("Ok(LaunchPlan {"));
    }

    /// The zone a plan resolved is BOUND, and the bind is READ BACK.
    ///
    /// Each half fails silently without the other, which is why one test pins
    /// both. A plan that resolves a zone and never binds it leaves the
    /// application on glibc's built-in UTC with nothing having failed — the
    /// exact symptomless wrong clock this path exists to remove. A bind stage
    /// 2 does not read back is the one entry in this `/etc` that the mount
    /// plan only asserts, while every other entry is proved from inside.
    #[test]
    fn the_application_zone_is_bound_and_then_read_back() {
        let prepare = TRANSITION
            .split_once("fn prepare_etc(")
            .unwrap()
            .1
            .split_once("fn prepare_mount_plan(")
            .unwrap()
            .0;
        assert!(
            prepare.contains("if let Some(timezone) = &application.timezone {"),
            "the mount plan no longer binds the zone the launch plan resolved, \
             so an application reads UTC whatever the system names"
        );
        assert!(prepare.contains("&etc.join(\"localtime\"),"));
        // Bounded to the function, as the half above is: unbounded, this
        // searches the rest of the file including the test module, so a
        // readback deleted from the shipped path would still be "found" in a
        // test that named it.
        let readback = TRANSITION
            .split_once("fn require_etc_plan(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(
            readback.contains("require_bound_zone(zone)?;"),
            "stage 2 no longer proves the bound zone from inside the jail, so \
             `/etc/localtime` is asserted by the plan and checked by nothing"
        );
        // Both ends check the magic, and for the same reason: glibc reads a
        // file that is not TZif as UTC and says nothing. Bounded and
        // comment-stripped like every half above — an assertion satisfied by
        // a mention in a comment or a test proves the mention, not the check.
        let authority = strip_comments(AUTHORITY);
        let resolve_zone = authority
            .split_once("fn resolve_zoneinfo_file(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(resolve_zone.contains("require_tzif(&file.path)?;"));
        let transition = strip_comments(TRANSITION);
        let bound_zone = transition
            .split_once("fn require_bound_zone_at(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(bound_zone.contains("authority::TZIF_MAGIC"));
        // Stage 2 asks stage 1's PAIR of containment questions, not one of
        // them: the zoneinfo root inside the runtime, the zone inside that
        // root. Checking a different rule on each side of the bind is how a
        // tree one side accepts aborts a fully-built jail on the other.
        assert!(bound_zone.contains("if !root.starts_with(&runtime) {"));
        assert!(bound_zone.contains("if !canonical.starts_with(&root) {"));

        // Host mode carries no zone at all: its inputs are fixture-owned, and
        // reaching for the developer's ambient `/etc/timezone` refused every
        // empty-runtime fixture on a machine that names one. Pinned because
        // nothing else executes `host_config`, so restoring the ambient path
        // leaves the suite entirely green.
        let host_config = authority
            .split_once("fn host_config(")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(
            host_config.contains("timezone: None,"),
            "host mode resolves a zone again, so a development launch reads \
             the developer's own `/etc/timezone` instead of the fixture's \
             configuration"
        );
    }

    #[test]
    fn cleanup_helper_owns_the_abandoned_leaf_protocol() {
        let managed = TRANSITION
            .split_once("impl ManagedCgroup")
            .unwrap()
            .1
            .split_once("pub fn launch_application")
            .unwrap()
            .0;
        let at = |needle: &str| {
            managed
                .find(needle)
                .unwrap_or_else(|| panic!("managed cgroup no longer contains {needle}"))
        };
        assert!(at("CgroupCleanup::spawn(") < at("cgroup::Instance::create("));
        assert!(managed.contains("drop(self.instance.take());\n        drop(self.cleanup.take());"));
        let bootstrap = TRANSITION
            .split_once("pub fn run_cgroup_cleanup_bootstrap")
            .unwrap()
            .1
            .split_once("pub fn run_cgroup_cleanup_watcher")
            .unwrap()
            .0;
        let watcher = TRANSITION
            .split_once("pub fn run_cgroup_cleanup_watcher")
            .unwrap()
            .1
            .split_once("fn cleanup_identity")
            .unwrap()
            .0;
        assert!(
            bootstrap
                .find("require_detached_session(")
                .unwrap_or_else(|| panic!("bootstrap session readback is absent"))
                < bootstrap
                    .find("Command::new(executable)")
                    .unwrap_or_else(|| panic!("watcher spawn is absent"))
        );
        assert!(
            watcher
                .find("require_detached_session(")
                .unwrap_or_else(|| panic!("watcher session readback is absent"))
                < watcher
                    .find("readiness.write_all(&CGROUP_CLEANUP_READY)")
                    .unwrap_or_else(|| panic!("watcher readiness is absent"))
        );
        assert_eq!(bootstrap.matches("sys::start_new_session()?").count(), 1);
        assert_eq!(watcher.matches("sys::start_new_session()?").count(), 1);
        assert_eq!(TRANSITION.matches(".current_dir(\"/\")").count(), 2);
        // The entries are the ONLY things that ever start anywhere but stage
        // 2's own `/`: four `current_dir` calls in the file, the two
        // explicit `/` above, the application entry's and the workspace
        // entry's, which is its plan's own admitted directory. A fifth reds
        // this.
        assert_eq!(TRANSITION.matches(".current_dir(").count(), 4);
        assert_eq!(
            TRANSITION
                .matches(".current_dir(&plan.working_directory);")
                .count(),
            1
        );
        assert_eq!(
            TRANSITION
                .matches("command.current_dir(directory);")
                .count(),
            1
        );
        // The entry is started through the fallback rather than directly,
        // so a directory that cannot be entered costs a fork and not the
        // launch. Both halves are pinned: run_application goes through
        // `spawn_entry`, and `spawn_entry` answers a failed first attempt
        // with one that names no directory.
        let run_application = TRANSITION
            .split_once("fn run_application(")
            .unwrap_or_else(|| panic!("run_application is absent"))
            .1
            .split_once("fn application_command(")
            .unwrap_or_else(|| panic!("application_command is absent"))
            .0;
        assert!(run_application.contains("spawn_entry(working_directory, &mut start)"));
        let spawn_entry = TRANSITION
            .split_once("fn spawn_entry<")
            .unwrap_or_else(|| panic!("spawn_entry is absent"))
            .1
            .split_once("fn run_application(")
            .unwrap_or_else(|| panic!("run_application is absent"))
            .0;
        assert!(spawn_entry.contains("Err(_) => spawn(None),"));
        // Stage 1 reads the caller's directory while it still stands in it:
        // the unshare and the mount plan after it are what make the answer
        // unreadable, so the read precedes them.
        let launch_application = TRANSITION
            .split_once("pub fn launch_application(")
            .unwrap_or_else(|| panic!("launch_application is absent"))
            .1;
        assert!(
            launch_application
                .find("caller_working_directory(&application.filesystems)")
                .unwrap_or_else(|| panic!("caller directory read is absent"))
                < launch_application
                    .find("sys::unshare_namespaces(")
                    .unwrap_or_else(|| panic!("launch unshare is absent"))
        );
        assert!(TRANSITION.contains("read_exact(&mut readiness)"));
        assert!(TRANSITION.contains("close_inherited_descriptors(cleanup_descriptor.as_slice())?;"));
        assert!(TRANSITION.contains(
            "let preserved: Vec<u32> = cleanup_descriptor\n            .into_iter()\n            .chain(generation_descriptors)\n            .collect();\n        close_inherited_descriptors(&preserved)?;"
        ));
        assert!(managed.contains("None if self.instance.is_none() => Ok(None)"));
        assert!(MAIN.contains("run_cgroup_cleanup_bootstrap(&membership)"));
        assert!(MAIN.contains("run_cgroup_cleanup_watcher(&membership)"));
        assert_eq!(CGROUP.matches("wait_until_empty(&directory)").count(), 1);
        let abandoned = CGROUP
            .split_once("pub(crate) fn remove_abandoned")
            .unwrap()
            .1
            .split_once("pub(crate) fn probe_active")
            .unwrap()
            .0;
        assert!(
            abandoned
                .find("fs::symlink_metadata(&directory)")
                .unwrap_or_else(|| panic!("abandoned leaf inspection is absent"))
                < abandoned
                    .find("require_delegation(&root, uid, gid)?")
                    .unwrap_or_else(|| panic!("delegation ownership check is absent"))
        );
        assert!(
            abandoned
                .find("owned_membership(expected, uid)?")
                .unwrap_or_else(|| panic!("cleanup identity planner is absent"))
                < abandoned
                    .find("fs::symlink_metadata(&root)")
                    .unwrap_or_else(|| panic!("delegation inspection is absent"))
        );
        let planner = CGROUP
            .split_once("fn owned_membership(")
            .unwrap_or_else(|| panic!("cleanup identity planner definition is absent"))
            .1
            .split_once("pub(crate) fn remove_abandoned")
            .unwrap_or_else(|| panic!("abandoned cleanup definition is absent"))
            .0;
        assert!(planner.contains("delegation.require_uid(uid)?"));

        // The target-kernel lifecycle proof uses this exact production
        // protocol, not a second cleanup implementation. Stage 1 creates
        // the managed leaf before the namespace transition; the shared
        // transition preserves the watcher, attaches stage 2 before its
        // release token, and stage 2 checks its own membership. The driver
        // checks both live processes twice, kills only stage 1, and then
        // waits for the watcher to remove the leaf.
        let kill_stage1 = TRANSITION
            .split_once("pub fn run_kill_reaps_stage_1")
            .unwrap()
            .1
            .split_once("fn parse_stage2_hold")
            .unwrap()
            .0;
        assert!(
            kill_stage1.find("ManagedCgroup::create(").unwrap()
                < kill_stage1.find("start_probe_instance(").unwrap()
        );
        assert!(kill_stage1
            .contains("ManagedCgroup::create(&executable, instance, limits, identity, false)?"));
        let shared_transition = TRANSITION
            .split_once("fn start_probe_instance(")
            .unwrap()
            .1
            .split_once("pub fn probe_transition")
            .unwrap()
            .0;
        assert!(
            shared_transition
                .find("application_cgroup.keepalive_descriptor()?")
                .unwrap()
                < shared_transition
                    .find("close_inherited_descriptors(cleanup_descriptor.as_slice())?")
                    .unwrap()
        );
        assert!(
            shared_transition
                .find("application_cgroup.attach(child.id())")
                .unwrap()
                < shared_transition
                    .find("proof_writer.write_all(&token)")
                    .unwrap()
        );
        assert!(TRANSITION.contains(
            "Stage2Action::KillHold { cgroup_membership } => {\n            \
             cgroup::require_current_membership(&cgroup_membership)?;"
        ));
        let observe = TRANSITION
            .split_once("fn observe_kill_reaps(")
            .unwrap()
            .1
            .split_once("fn require_instance_shape")
            .unwrap()
            .0;
        assert_eq!(
            observe
                .matches("cgroup::require_process_membership(")
                .count(),
            4
        );
        assert!(
            observe.find("stage1.kill()?").unwrap()
                < observe.find("cgroup::wait_until_removed(").unwrap()
        );
        assert!(
            CGROUP.contains("pub(crate) fn wait_until_removed(expected: &str, timeout: Duration)")
        );
    }

    #[test]
    fn application_launch_isolates_or_preserves_supervision_before_authority() {
        let shipped_main = MAIN.split_once("#[cfg(test)]").unwrap().0;
        assert!(MAIN.contains("transition::spawn_application_session(argv0, arguments)"));
        assert_eq!(
            shipped_main
                .matches("application_launch_kind(name, arguments.peek())")
                .count(),
            2
        );
        assert!(TRANSITION.contains("std::process::exit(code)"));
        assert!(TRANSITION.contains("std::process::exit(128_i32.saturating_add(signal))"));
        let arm = MAIN
            .split_once("transition::Mode::ApplicationSession")
            .unwrap()
            .1
            .split_once("transition::Mode::Probe")
            .unwrap()
            .0;
        assert!(
            arm.find("transition::contain_application_session(parent)?")
                .unwrap_or_else(|| panic!("application session containment is absent"))
                < arm
                    .find("launch_selected_application(argv0")
                    .unwrap_or_else(|| panic!("authority resolution is absent"))
        );

        let containment = TRANSITION
            .split_once("pub fn contain_application_session")
            .unwrap()
            .1
            .split_once("struct ProbeInstance")
            .unwrap()
            .0;
        let at = |needle: &str| {
            containment
                .find(needle)
                .unwrap_or_else(|| panic!("application containment no longer contains {needle}"))
        };
        assert!(at("sys::set_parent_death_signal()?") < at("require_direct_parent("));
        assert!(at("require_direct_parent(") < at("containment.terminal == 0"));
        assert!(at("containment.terminal == 0") < at("require_supervised_group("));
        assert!(at("require_direct_parent(") < at("sys::start_new_session()?"));
        assert!(at("sys::start_new_session()?") < at("require_detached_session("));
        assert_eq!(TRANSITION.matches("sys::start_new_session()?").count(), 3);
    }

    /// Stage 1 leaves the host's files behind once nothing before stage 2's
    /// token needs them, and changes the jail's keys only after stage 2 has
    /// checked a plan without any.
    #[test]
    fn keys_reach_only_a_browser_whose_empty_plan_was_checked() {
        let compact = |source: &str| -> String {
            strip_comments(source.split("mod tests").next().unwrap())
                .split_whitespace()
                .collect()
        };
        let transition = compact(TRANSITION);
        let body = |name: &str| {
            let rest = transition.split_once(&format!("fn{name}(")).unwrap().1;
            rest.split_once("}fn").unwrap().0.to_string()
        };
        let in_order = |body: &str, needles: &[&str]| {
            let mut from = 0;
            for needle in needles {
                from += body[from..]
                    .find(needle)
                    .unwrap_or_else(|| panic!("{needle} is absent or out of order"));
            }
        };
        in_order(
            &body("launch_application"),
            &[
                "letlive_keys=receives_keys(&application);",
                "sys::unshare_namespaces(",
                "command.spawn()?",
                "application_cgroup.attach(child.id())",
                "crate::bus::complete(",
                "iflive_keys{letentered=application_cgroup.hold_report()",
                "crate::key_feed::enter(",
                "child.kill()",
                "proof_writer.write_all(&token)",
                "read_with_keys(admission,&mutstage2_error,feed.as_mut())",
                "child.wait()?",
                "application_cgroup.finish()",
            ],
        );
        in_order(
            &transition[transition.find("pubfnrun_stage2(").unwrap()..],
            &[
                "iflive_keys{crate::key_feed::receive(",
                "enter_mount_plan()?;",
                "require_mount_plan(",
                "write_all(&[crate::key_feed::PLAN_CHECKED])?;",
                "clear_and_require_empty_capabilities()?;",
                "start_stage1_liveness_watcher()?;",
            ],
        );
        assert_eq!(transition.matches("key_feed::enter(").count(), 1);
        assert_eq!(transition.matches("open:open_granted,").count(), 1);
        assert_eq!(transition.matches("--security-key").count(), 0);

        // Its calls: bind what it holds, and never exec, fork or a thread.
        let feed = compact(KEY_FEED);
        for forbidden in ["unsafe", "Command", "thread", "setns", "/proc"] {
            assert!(!feed.contains(forbidden), "key_feed.rs: {forbidden}");
        }
        let calls: std::collections::BTreeSet<&str> = feed
            .split("sys::")
            .skip(1)
            .filter_map(|rest| {
                let end = rest.find(|c: char| !c.is_alphanumeric() && c != '_')?;
                let name = &rest[..end];
                (rest[end..].starts_with('(')).then_some(name)
            })
            .collect();
        assert_eq!(
            calls.into_iter().collect::<Vec<_>>(),
            [
                "ambient_capability",
                "capabilities",
                "mount",
                "pivot_root",
                "set_capabilities",
                "umount_detach",
                "unshare_mounts",
            ]
        );
        assert_eq!(compact(SYS).matches("unshare_mounts(").count(), 1);
        assert_eq!(LIVENESS.matches("std::process::exit(125)").count(), 1);
        assert!(!LIVENESS.contains("unsafe"));
    }

    /// Sharing a mount, receiving from one and a second mount namespace are
    /// key_feed.rs's alone (unsafe/td-jail.md): each is defined once in
    /// sys.rs, used once there, and named by no other module of td-jail.
    #[test]
    fn only_the_key_feed_shares_mounts() {
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let shipped_main = MAIN.split_once("mod confinement {").unwrap().0;
        let mut sources: Vec<(String, String)> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .chain(
                shipped_main
                    .split("path = \"")
                    .skip(1)
                    .map(|rest| rest.split_once('"').unwrap().0.to_string()),
            )
            .map(|name| {
                let source = std::fs::read_to_string(root.join(&name)).unwrap();
                (name, source)
            })
            .collect();
        let main = sources.iter_mut().find(|(name, _)| name == "main.rs");
        main.unwrap().1 = shipped_main.to_string();
        // Every `mod` line has its file here.
        let modules = shipped_main
            .lines()
            .filter(|line| line.starts_with("mod "))
            .count();
        assert_eq!(sources.len(), modules + 1);

        for (name, source) in &sources {
            let source = strip_comments(source);
            let expected = usize::from(matches!(name.as_str(), "key_feed.rs" | "sys.rs"));
            for word in ["MS_SHARED", "MS_SLAVE", "unshare_mounts"] {
                assert_eq!(source.matches(word).count(), expected, "{name}: {word}");
            }
        }
    }

    /// The terminal grant's order: acquired and read back before any
    /// registration, namespace or cgroup exists; cloned for stage 2 only
    /// after the descriptor sweep; proved again by stage 2 before it mounts
    /// anything and before the entry is given it.
    #[test]
    fn the_terminal_grant_is_acquired_first_and_read_back_in_stage_2() {
        let launch = TRANSITION
            .split_once("pub fn launch_application")
            .unwrap()
            .1;
        let at = |needle: &str| {
            launch
                .find(needle)
                .unwrap_or_else(|| panic!("launch_application no longer contains {needle}"))
        };
        assert!(
            at("td-jail launch identity changed after authority resolution")
                < at("acquire_fresh_terminal()?")
        );
        assert!(at("acquire_fresh_terminal()?") < at("crate::bus::register("));
        assert!(at("acquire_fresh_terminal()?") < at("sys::unshare_namespaces("));
        assert!(
            at("close_inherited_descriptors(&preserved)?")
                < at("stage2_output = if application.terminal")
        );
        assert!(at("stage2_output = if application.terminal") < at(".stdout(stage2_output)"));
        assert_eq!(TRANSITION.matches("acquire_fresh_terminal()?").count(), 1);
        assert_eq!(
            TRANSITION
                .matches("sys::acquire_controlling_terminal()")
                .count(),
            1
        );

        let acquire = TRANSITION
            .split_once("fn acquire_fresh_terminal()")
            .unwrap()
            .1;
        let at = |needle: &str| {
            acquire
                .find(needle)
                .unwrap_or_else(|| panic!("acquire_fresh_terminal no longer contains {needle}"))
        };
        assert!(
            at("PTY_SLAVE_MAJORS.contains(&stdin.device.0)")
                < at("sys::acquire_controlling_terminal()")
        );
        assert!(
            at("before.session != std::process::id()") < at("sys::acquire_controlling_terminal()")
        );
        assert!(
            at("sys::acquire_controlling_terminal()")
                < at("require_terminal_numbers(\"launcher stdin\"")
        );

        let stage2 = TRANSITION.split_once("pub fn run_stage2(").unwrap().1;
        let at = |needle: &str| {
            stage2
                .find(needle)
                .unwrap_or_else(|| panic!("run_stage2 no longer contains {needle}"))
        };
        assert!(at("require_only_stdio_descriptors()?") < at("require_stage2_terminal(terminal"));
        assert!(at("require_stage2_terminal(terminal") < at("enter_mount_plan()?"));
        assert!(
            at("require_stage2_terminal(terminal")
                < at("run_application(\n                &entry,")
        );
        assert!(TRANSITION
            .contains("const PTY_SLAVE_MAJORS: std::ops::RangeInclusive<u64> = 136..=143;"));
        assert!(TRANSITION.contains("const TERMINAL_NODE: (&str, u64, u64) = (\"tty\", 5, 0);"));

        // One open terminal is device, filesystem AND inode: two devpts
        // instances can number a slave alike. The descriptor stage 2 writes
        // is the one `TIOCSCTTY` acted on.
        assert!(TRANSITION.contains("filesystem: metadata.dev(),"));
        assert!(TRANSITION.contains("inode: metadata.ino(),"));
        let clone = TRANSITION
            .split_once("fn clone_terminal_descriptor()")
            .unwrap()
            .1;
        assert!(
            clone
                .find("io::stdin().as_fd().try_clone_to_owned()")
                .unwrap()
                < clone.find('}').unwrap()
        );
        // The transition probe runs in its caller's session and asserts
        // nothing about terminals; only a launch does.
        let readback = TRANSITION
            .split_once("fn require_stage2_terminal(")
            .unwrap()
            .1;
        assert!(
            readback.find("if !terminal && !launch {").unwrap()
                < readback.find("process_containment(").unwrap()
        );
        // The one description is proved bound where `TERMINFO` says, and the
        // cleanup tree gets no duplicate of the terminal.
        let etc = TRANSITION.split_once("fn require_etc_plan(").unwrap().1;
        assert!(etc.contains("require_bound_terminfo(mountinfo, name)?"));
        let cleanup = TRANSITION
            .split_once("fn spawn(executable: &Path, membership: &str, terminal: bool)")
            .unwrap()
            .1;
        assert!(
            cleanup.find("Stdio::null()").unwrap() < cleanup.find(".stderr(diagnostics)").unwrap()
        );
    }

    #[test]
    fn syscall_and_argument_rosters_are_pinned() {
        let shipped_sys = SYS.split_once("#[cfg(test)]").unwrap().0;
        for syscall in [
            "const SYS_CLOSE: usize = 3;",
            "const SYS_IOCTL: usize = 16;",
            "const SYS_WAIT4: usize = 61;",
            "const SYS_KILL: usize = 62;",
            "const SYS_SETSID: usize = 112;",
            "const SYS_CAPGET: usize = 125;",
            "const SYS_CAPSET: usize = 126;",
            "const SYS_PIVOT_ROOT: usize = 155;",
            "const SYS_PRCTL: usize = 157;",
            "const SYS_MOUNT: usize = 165;",
            "const SYS_UMOUNT2: usize = 166;",
            "const SYS_UNSHARE: usize = 272;",
            "const SYS_PRLIMIT64: usize = 302;",
            "const SYS_SECCOMP: usize = 317;",
        ] {
            assert!(SYS.contains(syscall), "missing syscall pin: {syscall}");
        }
        assert_eq!(SYS.matches("const SYS_").count(), 14);
        assert!(SYS.contains("const BASE_NAMESPACE_FLAGS: usize ="));
        assert!(SYS.contains("const ISOLATED_NETWORK_FLAGS: usize ="));
        for flag in [
            "pub const MS_RDONLY: usize = 0x1;",
            "pub const MS_NOSUID: usize = 0x2;",
            "pub const MS_NODEV: usize = 0x4;",
            "pub const MS_NOEXEC: usize = 0x8;",
            "pub const MS_REMOUNT: usize = 0x20;",
            "pub const MS_BIND: usize = 0x1000;",
            "pub const MS_REC: usize = 0x4000;",
            "pub const MS_PRIVATE: usize = 0x4_0000;",
            "pub const MS_SLAVE: usize = 0x8_0000;",
            "pub const MS_SHARED: usize = 0x10_0000;",
            "pub const MNT_DETACH: usize = 0x2;",
        ] {
            assert!(SYS.contains(flag), "missing mount flag pin: {flag}");
        }
        assert_eq!(SYS.matches("pub const MS_").count(), 10);
        assert!(SYS.contains("const LINUX_CAPABILITY_VERSION_3: u32 = 0x2008_0522;"));
        assert!(SYS.contains("const PR_SET_PDEATHSIG: usize = 1;"));
        assert!(SYS.contains("const PR_GET_DUMPABLE: usize = 3;"));
        assert!(SYS.contains("const PR_SET_DUMPABLE: usize = 4;"));
        assert!(SYS.contains("const PR_CAPBSET_READ: usize = 23;"));
        assert!(SYS.contains("const PR_CAPBSET_DROP: usize = 24;"));
        assert!(SYS.contains("const PR_SET_NO_NEW_PRIVS: usize = 38;"));
        assert!(SYS.contains("const PR_GET_NO_NEW_PRIVS: usize = 39;"));
        assert!(SYS.contains("const PR_CAP_AMBIENT: usize = 47;"));
        assert!(SYS.contains("const PR_CAP_AMBIENT_IS_SET: usize = 1;"));
        assert!(SYS.contains("const PR_CAP_AMBIENT_RAISE: usize = 2;"));
        assert!(SYS.contains("const PR_CAP_AMBIENT_CLEAR_ALL: usize = 4;"));
        assert_eq!(SYS.matches("const PR_").count(), 11);
        assert_eq!(SYS.matches("const PR_CAP_AMBIENT_").count(), 3);
        assert!(SYS.contains("pub const CAP_SETPCAP: u32 = 8;"));
        assert!(SYS.contains("pub const CAP_SYS_ADMIN: u32 = 21;"));
        assert!(SYS.contains("pub(crate) const SIGKILL: i32 = 9;"));
        assert!(SYS.contains("pub(crate) const SIGTERM: i32 = 15;"));
        assert!(SYS.contains(
            "pub fn terminate_namespace() -> io::Result<()> {\n    signal_namespace(SIGTERM)\n}"
        ));
        assert!(SYS.contains(
            "pub fn kill_namespace() -> io::Result<()> {\n    signal_namespace(SIGKILL)\n}"
        ));
        assert_eq!(shipped_sys.matches("SYS_KILL,").count(), 1);
        assert_eq!(shipped_sys.matches("signal_namespace(").count(), 3);
        assert!(SYS.contains("std::ptr::from_mut(&mut data) as usize"));
        assert!(SYS.contains("std::ptr::from_ref(&data) as usize"));
        assert!(SYS.contains("check(syscall5(SYS_UNSHARE, flags, 0, 0, 0, 0))"));
        assert!(SYS.contains("const CLONE_NEWIPC: usize = 0x0800_0000;"));
        assert!(SYS.contains("check(syscall5(SYS_UNSHARE, CLONE_NEWIPC, 0, 0, 0, 0))"));
        assert!(SYS.contains("check(syscall5(SYS_UNSHARE, CLONE_NEWNS, 0, 0, 0, 0))"));
        let mount = TRANSITION.split_once("fn enter_mount_plan()").unwrap().1;
        let (before_ipc, after_ipc) = mount
            .split_once(
                "crate::ipc_namespace::isolate(Path::new(&proc_directory), sys::unshare_ipc)?;",
            )
            .unwrap();
        assert!(before_ipc.contains("let proc_target = cstring(&proc_directory)?;"));
        assert!(before_ipc.contains("mount fresh PID-namespace procfs"));
        assert!(after_ipc.starts_with("\n\n    let new_root ="));
        assert!(SYS.contains("const SECCOMP_SET_MODE_FILTER: usize = 1;"));
        assert!(SYS.contains("const SIOCGIFFLAGS: usize = 0x8913;"));
        assert!(SYS.contains("const SIOCSIFFLAGS: usize = 0x8914;"));
        assert!(SYS.contains("const IFF_UP: i16 = 0x1;"));
        assert_eq!(shipped_sys.matches("SYS_IOCTL,").count(), 3);
        assert!(SYS.contains("const TIOCSCTTY: usize = 0x540e;"));
        assert!(SYS.contains("check(syscall5(SYS_IOCTL, 0, TIOCSCTTY, 0, 0, 0))"));
        assert_eq!(shipped_sys.matches("TIOCSCTTY,").count(), 1);
        assert_eq!(shipped_sys.matches("SYS_SETSID,").count(), 1);
        assert_eq!(shipped_sys.matches("SIOCGIFFLAGS,").count(), 1);
        assert_eq!(shipped_sys.matches("SIOCSIFFLAGS,").count(), 1);
        assert_eq!(shipped_sys.matches("read_interface_flags(fd,").count(), 2);
        assert_eq!(shipped_sys.matches("write_interface_flags(fd,").count(), 1);
        assert_eq!(shipped_sys.matches("SYS_PRLIMIT64,").count(), 2);
        assert!(SYS.contains("const RLIMIT_DATA: usize = 2;"));
        assert!(SYS.contains("struct Rlimit64"));
        assert!(SYS.contains("std::mem::size_of::<Rlimit64>(), 16"));
        assert!(!shipped_sys.contains("request: usize"));
        assert!(SYS.contains("std::mem::size_of::<IfreqFlags>(), 40"));
        assert!(SYS.contains("const SECCOMP_FILTER_FLAG_LOG: usize = 2;"));
        assert!(SYS.contains(
            "let flags = if log_denials {\n        SECCOMP_FILTER_FLAG_LOG\n    } else {\n        0\n    };"
        ));
        assert!(SYS.contains(
            "SYS_SECCOMP,\n        SECCOMP_SET_MODE_FILTER,\n        flags,\n        std::ptr::from_ref(&program) as usize,\n        0,\n        0,"
        ));
        assert!(TRANSITION.contains("sys::MS_REC | sys::MS_PRIVATE"));
        let reaper_mount = TRANSITION
            .split_once("fn mount_reaper_probe")
            .unwrap()
            .1
            .split_once("fn last_capability")
            .unwrap()
            .0;
        assert!(reaper_mount.contains(
            "remount_read_only(&target, sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV)?;"
        ));
        assert!(TRANSITION.contains(
            "REAPER_PROBE_PATH,\n            None,\n            &[\"ro\", \"nosuid\", \"nodev\"],\n            &[\"rw\", \"noexec\"],"
        ));
        assert!(!reaper_mount.contains("fs::copy"));
    }

    #[test]
    fn transition_is_the_only_syscall_caller() {
        let shipped_main = MAIN.split_once("#[cfg(test)]").unwrap().0;
        assert_eq!(
            TRANSITION
                .matches("sys::unshare_namespaces(true)?;")
                .count(),
            1
        );
        // The probe's, the application launch's and the workspace launch's,
        // with a fixed profile selecting network isolation.
        assert_eq!(TRANSITION.matches("sys::unshare_namespaces(").count(), 3);
        assert_eq!(
            TRANSITION
                .matches("sys::unshare_namespaces(!plan.shared_network).map_err(|error|")
                .count(),
            1
        );
        assert!(TRANSITION
            .contains("sys::unshare_namespaces(application.isolate_network).map_err(|error|"));
        assert!(TRANSITION
            .contains(".require_application_change(&before, application.isolate_network)?;"));
        assert!(TRANSITION
            .contains("if application.isolate_network {\n            sys::bring_up_loopback()"));
        assert!(TRANSITION.contains(
            "let flags = sys::MS_BIND\n        | if source_kind == FilesystemSourceKind::Directory {\n            sys::MS_REC"
        ));
        // The definition, its two application callers, and the workspace
        // kind's system trees, /etc, programs and pinned private-home view.
        assert_eq!(TRANSITION.matches("mount_bind_kind(").count(), 8);
        // A flag the host set is kept: read-only and noexec only ever add.
        assert_eq!(
            TRANSITION
                .matches(
                    "let flags = grant_mount_policy_flags(\n            read_only || row.read_only,\n            executable && !row.options.contains(\"noexec\"),\n        );"
                )
                .count(),
            1
        );
        // Exec is granted only to the workspace kind's worktrees, programs
        // and host system trees; every application grant passes `false`.
        assert_eq!(TRANSITION.matches("mount_grant(tree, true)?;").count(), 1);
        assert_eq!(
            TRANSITION
                .matches("apply_grant_mount_policy(Path::new(&target), true, true)")
                .count(),
            1
        );
        assert_eq!(
            TRANSITION
                .matches("apply_grant_mount_policy(&target, true, true)?;")
                .count(),
            1
        );
        assert!(TRANSITION.contains("fn mount_filesystem_grant(grant: &FilesystemGrant) -> io::Result<()> {\n    mount_grant(grant, false)\n}"));
        let grant_flags = TRANSITION
            .split_once("fn grant_mount_policy_flags")
            .unwrap()
            .1
            .split_once("fn require_grant_mount_policy")
            .unwrap()
            .0;
        assert!(grant_flags.contains(
            "let mut flags = sys::MS_REMOUNT | sys::MS_BIND | sys::MS_NOSUID | sys::MS_NODEV;"
        ));
        assert!(grant_flags.contains("if !executable {\n        flags |= sys::MS_NOEXEC;\n    }"));
        assert!(grant_flags.contains("flags |= sys::MS_RDONLY;"));
        for call in [
            "sys::close(",
            "sys::bring_up_loopback(",
            "sys::wait_any(",
            "sys::kill_namespace(",
            "sys::start_new_session(",
            "sys::mount(",
            "sys::pivot_root(",
            "sys::umount_detach(",
            "sys::capabilities(",
            "sys::set_capabilities(",
            "sys::clear_ambient_capabilities(",
            "sys::set_parent_death_signal(",
            "sys::raise_ambient_sys_admin(",
            "sys::ambient_capability(",
            "sys::drop_bounding_capability(",
            "sys::bounding_capability(",
            "sys::set_no_new_privileges(",
            "sys::no_new_privileges(",
            "sys::set_dumpable(",
            "sys::dumpable(",
            "sys::set_and_require_data_limit(",
            "sys::install_seccomp_filter(",
        ] {
            assert!(TRANSITION.contains(call), "missing syscall caller: {call}");
        }
        // One caller per kind, each installing exactly one filter.
        assert_eq!(
            TRANSITION.matches("sys::install_seccomp_filter(").count(),
            2,
            "two observed filters prove Firefox nested its own filter only while td-jail installs exactly one"
        );
        assert_eq!(
            TRANSITION
                .matches("sys::install_seccomp_filter(&program, false)?;")
                .count(),
            1
        );
        assert!(TRANSITION.contains("install_workspace_seccomp_filter(plan.development)?;"));
        assert_eq!(FIREFOX.matches("sandbox.filters >= 2").count(), 1);
        assert!(TRANSITION.contains("sys::terminate_namespace,"));
        assert!(!shipped_main.contains("sys::"));
        assert!(!AUTHORITY.contains("sys::"));
        assert!(!CGROUP.contains("sys::"));
        assert!(!TRANSITION.contains("pre_exec"));
        assert!(!TRANSITION.contains("use std::os::unix::process::CommandExt;"));
        assert!(!TRANSITION.contains(".process_group(0)"));
        assert!(!TRANSITION.contains("fork("));
        assert!(TRANSITION.contains("const TEST_LEAK_ENV: &str = \"TD_JAIL_TEST_LEAK_FD\";"));
        assert!(TRANSITION.contains(".into_raw_fd()"));
        assert!(TRANSITION.contains("require_descriptor_closed(descriptor)?;"));
        assert!(TRANSITION.contains("clear_and_require_empty_capabilities()?;"));
        assert!(TRANSITION.contains(
            "install_application_seccomp_filter(application_filter, firefox_seccomp_probe, native_render)"
        ));
        assert!(TRANSITION.contains("probe_pid1_lifecycle()?;"));
        // The workspace kind's stage 2 and entry add two; its entry's
        // environment is the fixed `workspace::environment`, the spec's
        // path directories first on its `PATH`.
        assert_eq!(TRANSITION.matches(".env_clear()").count(), 6);
        assert_eq!(TRANSITION.matches(".envs(").count(), 3);
        assert!(TRANSITION
            .contains("workspace::ca_environment(Path::new(authority::CA_BUNDLE_PATH).is_file())"));
        // The one variable outside the validated list, and only through its
        // autotest-gated helper.
        assert_eq!(
            TRANSITION
                .matches(".env(AUTOMATION_SYSTEM_ACCESS, \"1\")")
                .count(),
            1
        );
        // Its definition, the one launch that uses it, and its unit test.
        assert_eq!(
            TRANSITION.matches("set_application_environment(").count(),
            3
        );
        assert_eq!(
            TRANSITION
                .matches(".envs(workspace::environment(&plan.home, &plan.path, plan.runtime))")
                .count(),
            1
        );
        assert!(SECCOMP.contains("pub(crate) const STANDARD_FILTER:"));
        assert!(SECCOMP.contains("const OFFSET_NR: u32 = 0;"));
        assert!(SECCOMP.contains("const OFFSET_ARCH: u32 = 4;"));
        assert!(SECCOMP.contains("const OFFSET_ARG0_LOW: u32 = 16;"));
        assert!(SECCOMP.contains("const OFFSET_ARG1_LOW: u32 = 24;"));
    }

    #[test]
    fn syscall_abi_has_all_five_arguments_and_memory_is_not_hidden() {
        for register in [
            "inlateout(\"rax\") n as isize => ret",
            "in(\"rdi\") a1",
            "in(\"rsi\") a2",
            "in(\"rdx\") a3",
            "in(\"r10\") a4",
            "in(\"r8\") a5",
            "out(\"rcx\") _",
            "out(\"r11\") _",
        ] {
            assert!(
                SYS.contains(register),
                "missing syscall ABI pin: {register}"
            );
        }
        assert!(SYS.contains("options(nostack)"));
        assert!(!SYS.contains("options(nostack, nomem)"));
    }
}
