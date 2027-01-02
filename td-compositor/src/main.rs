#![deny(unsafe_code)]

#[allow(dead_code, reason = "shared immutable application policy")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-busd/src/app_policy.rs"
)]
mod app_policy;

// The shared outline face, mounted alongside td-widgets’ bitmap font:
// the chrome's text draws through it (text.rs).
#[allow(dead_code, reason = "shared outline font modules")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-coverage/src/atlas.rs"
)]
mod atlas;
#[allow(dead_code, reason = "shared outline font modules")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-coverage/src/coverage.rs"
)]
mod coverage;
#[allow(dead_code, reason = "shared outline font modules")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-coverage/src/face.rs")]
mod face;
#[allow(dead_code, reason = "shared outline font modules")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-ui/src/face_file.rs")]
mod face_file;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-widgets/src/font_search.rs"
)]
mod font_search;
// What `coverage` rounds and roots through, by std's methods.
#[allow(dead_code, reason = "shared td-coverage arithmetic")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-coverage/src/std_math.rs"
)]
mod math;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-font/src/psf2.rs")]
mod psf2;
#[allow(dead_code, reason = "shared outline font modules")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-font/src/sfnt.rs")]
mod sfnt;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-font/src/style.rs")]
mod style;

// td-png's encoder for Print's picture, over td-inflate's DEFLATE encoder and
// the engine's CRC, which it reaches as `crate::deflate` and `crate::crc32`
// (td-png/DESIGN.md, "The encoder"). The decoder is not mounted.
#[allow(dead_code, reason = "the engine CRC's other entry points")]
#[cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]
#[cfg_attr(not(feature = "target-recipe"), path = "../../engine/src/crc32.rs")]
mod crc32;
#[allow(dead_code, reason = "the encoder's gzip framing is unused here")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-inflate/src/deflate.rs"
)]
mod deflate;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-png/src/encode.rs")]
mod png_encode;
#[allow(dead_code, reason = "only the streaming SHA-256 state is needed")]
#[cfg_attr(not(feature = "target-recipe"), path = "../../engine/src/sha256.rs")]
mod sha256;
// td-alloc's fallible growth: the grant requests' text, and the engine
// inflater `deflate.rs`'s own tests read their output back through.
#[allow(dead_code)]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-alloc/src/lib.rs")]
mod allocation;
mod desktop;
mod desktop_viewport;
#[allow(dead_code)]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-desktop-protocol/src/wire.rs"
)]
mod desktop_wire;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-fs/src/device.rs")]
mod device;
#[cfg(test)]
#[allow(dead_code)]
#[cfg_attr(
    test,
    allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::indexing_slicing,
        clippy::panic
    )
)]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-inflate/src/gzip.rs")]
mod gzip;
// td-fs's fixture guard, for tests that own a directory.
#[cfg(test)]
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-fs/src/temp_dir.rs")]
mod temp_dir;

mod attention;
mod audio;
mod authority;
mod bar;
mod buffer;
mod client;
mod client_resources;
mod clock;
mod commit;
mod configure;
mod conn;
mod control;
mod copier;
// The copy helper's request, one definition with td-dmabuf-copy's: the
// compositor encodes what the helper decodes.
#[allow(dead_code, reason = "the helper's half: decode and check")]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-dmabuf-copy/src/wire.rs"
)]
mod copy_wire;
mod display;
mod dmabuf;
mod drm;
mod fence;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-widgets/src/filter.rs"
)]
mod filter;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-widgets/src/font.rs")]
mod font;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-widgets/src/font_data.rs"
)]
mod font_data;
mod frame_clock;
mod framebuffer;
mod gpu;
mod headless;
mod help;
mod input;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-jobs/src/name.rs")]
mod job_name;
mod keyboard;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-keyboard/keymap.rs")]
mod keymap;
mod launcher;
mod launcher_table;
mod layout;
mod ledger;
mod limits;
mod open_with;
mod output;
mod pointer;
mod positioner;
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-ui/src/proc_status.rs"
)]
mod proc_status;
mod quit_target;
// The names of the person's own entries, one copy with td-term.
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-term/src/entry_names.rs"
)]
#[allow(dead_code)] // The card reads a listing; td-term writes one.
mod entry_names;
// The one grammar of a td-mux:// link and the links it is tested with.
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-mux-core/src/link.rs")]
mod link;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-vt/src/reportable.rs")]
mod reportable;
mod runtime;
mod scene;
mod screenshot;
mod seat_queue;
mod secret_client;
// td-secret's memory rules for a process holding a PIN (secret_client.rs).
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../td-calendar/src/gregorian.rs"
)]
mod gregorian;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-secret/src/memory.rs")]
mod secret_memory;
mod server;
mod session;
mod socket;
mod sys;
mod text;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-civil/src/tzif.rs")]
mod timezone;
mod ui;
mod update_status;
mod vm_bridge;
mod vm_wire;
#[cfg_attr(not(feature = "target-recipe"), path = "../../td-widgets/src/wire.rs")]
mod wire;
// The workload account ledger the application policy resolves uids from.
#[allow(
    dead_code,
    reason = "the compositor reads the ledger; td-firstboot seeds it"
)]
#[cfg_attr(
    not(feature = "target-recipe"),
    path = "../../engine/src/workload_accounts.rs"
)]
mod workload_accounts;

use framebuffer::Framebuffer;
use output::OutputBackend;
use runtime::Runtime;
use std::env;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process;
use std::sync::{Arc, Mutex};

const MAX_UI_DIMENSION: usize = 16_384;
/// One picture at most: an 8K screen's, 7680 by 4320, is 127 MiB. A card's
/// mode also stays within what the machine's memory allows it
/// (`limits::Limits::output_bytes`).
const MAX_UI_FRAME_BYTES: usize = 128 * 1024 * 1024;
/// The most keys a `wl_keyboard.enter` may report as already held. One
/// spelling for every client, for the reason `verify_keymap` is one function:
/// a bound copied is a bound that stays agreed until exactly one copy moves.
/// td's own server cannot legitimately reach it — `input.rs` caps its pressed
/// set at `MAX_XKB_EVDEV_KEY` — so it bounds what another compositor claims.
const MAX_HELD_KEYS: usize = 256;

fn usage() -> String {
    "usage: td-compositor run (--card PATH [--framebuffer PATH] | --framebuffer PATH) \
     --input DIR --socket PATH \
     --portal-socket PATH [--control-socket PATH] \
     (--launcher-client PATH --terminal-client PATH | \
     --terminal-authority stdin) \
     [--application-ready-socket PATH --application-app-id ID \
     --application-content-rgb-a RGB --application-content-rgb-b RGB] | \
     td-compositor headless --session-dir NEW_ABSOLUTE_PATH --width N --height N \
     [--input-control enabled] [--capture-control enabled] [--clipboard-control enabled] | \
     td-compositor probe-terminal-authority | \
     td-compositor gpu-selftest | \
     td-compositor probe SOCKET | \
     td-compositor probe-application SOCKET ID RGB_A RGB_B [--quiet] | \
     td-compositor selftest\n\
     --terminal-authority's card reads the image's launcher table. \
     --framebuffer beside --card is driven only when the card does not exist."
        .into()
}

fn client_usage() -> String {
    "usage: td-ui-demo run --socket PATH --ready-socket PATH | \
     td-ui-demo probe READY_SOCKET | td-ui-demo selftest [--shared-network]"
        .into()
}

/// td's own flags are text; only a child's argv is bytes. Refusing is what
/// `env::args()` did by panicking, said in words.
fn utf8_args(args: &[OsString]) -> Result<Vec<String>, String> {
    args.iter()
        .map(|argument| {
            argument
                .clone()
                .into_string()
                .map_err(|raw| format!("argument '{}' is not UTF-8", raw.to_string_lossy()))
        })
        .collect()
}

/// Which program this binary was invoked as. Three installed names share one
/// artifact; the fixture keeps the compositor basename, so its authenticated
/// identity and exact `/app` entry jointly select the demo personality.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Personality {
    Compositor,
    Demo,
    /// The control client: not a Wayland client at all, which is why it is a
    /// name of this artifact rather than a program of its own — the request
    /// vocabulary and the compositor that answers it are one module, and two
    /// binaries built from it could not disagree about the wire.
    Control,
}

impl Personality {
    fn of(executable: &str, jail_fixture: bool) -> Personality {
        if jail_fixture && executable == client::JAIL_FIXTURE_ENTRY {
            return Personality::Demo;
        }
        let name = Path::new(executable)
            .file_name()
            .and_then(|name| name.to_str());
        match name {
            Some("td-ui-demo") => Personality::Demo,
            Some("td-ctl") => Personality::Control,
            _ => Personality::Compositor,
        }
    }

    fn for_args(self, args: &[OsString]) -> Self {
        if self == Self::Compositor && args.first().is_some_and(|arg| arg == "gpu-selftest") {
            Self::Control
        } else {
            self
        }
    }

    fn program(self) -> &'static str {
        match self {
            Personality::Compositor => "td-compositor",
            Personality::Demo => "td-ui-demo",
            Personality::Control => "td-ctl",
        }
    }
}

/// Where the compositor draws. `Framebuffer` is fbdev; `Card` is a DRM
/// primary node the KMS backend takes mastership of and flips on, with the
/// fbdev node to drive instead when the machine has no such card.
#[derive(Debug, Eq, PartialEq)]
enum OutputDevice {
    Framebuffer(PathBuf),
    Card {
        card: PathBuf,
        fallback: Option<PathBuf>,
    },
}

/// The backend `run` opens, once the card's existence is known.
#[derive(Debug, Eq, PartialEq)]
enum Backend<'a> {
    Framebuffer(&'a Path),
    Card(&'a Path),
}

/// Choose the backend. `inspect` answers whether the card node exists, and is
/// asked only when there is a fallback to take.
///
/// The fallback is for a machine with NO card, and nothing else: only a
/// `NotFound` takes it. A card that exists but cannot be inspected, opened or
/// modeset is an error, never masked by quietly drawing somewhere else.
fn select_backend(
    output: &OutputDevice,
    inspect: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<Backend<'_>, String> {
    match output {
        OutputDevice::Framebuffer(path) => Ok(Backend::Framebuffer(path)),
        OutputDevice::Card {
            card,
            fallback: None,
        } => Ok(Backend::Card(card)),
        OutputDevice::Card {
            card,
            fallback: Some(framebuffer),
        } => match inspect(card) {
            Ok(()) => Ok(Backend::Card(card)),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(Backend::Framebuffer(framebuffer))
            }
            Err(error) => Err(format!("inspect DRM device {}: {error}", card.display())),
        },
    }
}

/// Whether the card exists. td-seatd's link being there with nothing behind it is
/// a card that went away, not a machine with none: only the fallback's `NotFound`
/// means that, so this must not answer it.
fn inspect_card(card: &Path) -> std::io::Result<()> {
    match std::fs::metadata(card) {
        Ok(_) => Ok(()),
        Err(error)
            if error.kind() == std::io::ErrorKind::NotFound
                && std::fs::symlink_metadata(card).is_ok() =>
        {
            Err(std::io::Error::other("the card it names is gone"))
        }
        Err(error) => Err(error),
    }
}

struct RunOptions {
    output: OutputDevice,
    input: PathBuf,
    socket: PathBuf,
    portal_socket: PathBuf,
    launcher_client: Option<PathBuf>,
    terminal_client: Option<PathBuf>,
    terminal_authority: bool,
    /// Absent by DEFAULT, and absent means there is no control socket to
    /// reach: a session that was not asked for one exposes none, so the way
    /// to turn the surface off is not to configure it.
    control_socket: Option<PathBuf>,
    application_ready_socket: Option<PathBuf>,
    application_app_id: Option<String>,
    application_content_rgb_a: Option<String>,
    application_content_rgb_b: Option<String>,
}

impl RunOptions {
    fn observer_socket(&self, autotest: bool) -> Option<&Path> {
        // The installed service supplies the oracle arguments on every boot.
        self.application_ready_socket
            .as_deref()
            .filter(|_| !self.terminal_authority || autotest)
    }
}

fn parse_run(args: &[String]) -> Result<RunOptions, String> {
    let mut framebuffer = None;
    let mut card = None;
    let mut input = None;
    let mut socket = None;
    let mut portal_socket = None;
    let mut launcher_client = None;
    let mut terminal_client = None;
    let mut terminal_authority = false;
    let mut control_socket = None;
    let mut application_ready_socket = None;
    let mut application_app_id = None;
    let mut application_content_rgb_a = None;
    let mut application_content_rgb_b = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args
            .get(index)
            .ok_or_else(|| "missing compositor flag".to_string())?;
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag.as_str() {
            "--framebuffer" if framebuffer.is_none() => framebuffer = Some(PathBuf::from(value)),
            "--card" if card.is_none() => card = Some(PathBuf::from(value)),
            "--input" if input.is_none() => input = Some(PathBuf::from(value)),
            "--socket" if socket.is_none() => socket = Some(PathBuf::from(value)),
            "--portal-socket" if portal_socket.is_none() => {
                portal_socket = Some(PathBuf::from(value))
            }
            "--launcher-client" if launcher_client.is_none() => {
                launcher_client = Some(PathBuf::from(value))
            }
            "--terminal-client" if terminal_client.is_none() => {
                terminal_client = Some(PathBuf::from(value))
            }
            "--terminal-authority" if !terminal_authority => {
                if value != "stdin" {
                    return Err("--terminal-authority requires stdin".into());
                }
                terminal_authority = true;
            }
            "--control-socket" if control_socket.is_none() => {
                control_socket = Some(PathBuf::from(value))
            }
            "--application-ready-socket" if application_ready_socket.is_none() => {
                application_ready_socket = Some(PathBuf::from(value))
            }
            "--application-app-id" if application_app_id.is_none() => {
                application_app_id = Some(value.clone())
            }
            "--application-content-rgb-a" if application_content_rgb_a.is_none() => {
                application_content_rgb_a = Some(value.clone())
            }
            "--application-content-rgb-b" if application_content_rgb_b.is_none() => {
                application_content_rgb_b = Some(value.clone())
            }
            "--framebuffer"
            | "--card"
            | "--input"
            | "--socket"
            | "--portal-socket"
            | "--launcher-client"
            | "--terminal-client"
            | "--terminal-authority"
            | "--control-socket"
            | "--application-ready-socket"
            | "--application-app-id"
            | "--application-content-rgb-a"
            | "--application-content-rgb-b" => {
                return Err(format!("duplicate flag '{flag}'"));
            }
            _ => return Err(format!("unrecognised argument '{flag}'")),
        }
        index += 2;
    }
    let output = match (framebuffer, card) {
        (Some(path), None) => OutputDevice::Framebuffer(path),
        (fallback, Some(card)) => OutputDevice::Card { card, fallback },
        (None, None) => return Err("--card or --framebuffer is required".into()),
    };
    if terminal_client.is_some() == terminal_authority {
        return Err("exactly one --terminal-client or --terminal-authority is required".into());
    }
    if launcher_client.is_some() == terminal_authority {
        return Err(
            "--launcher-client is the direct launcher's; the authority's card reads the launcher table"
                .into(),
        );
    }
    if application_ready_socket.is_some() != application_app_id.is_some()
        || application_ready_socket.is_some() != application_content_rgb_a.is_some()
        || application_ready_socket.is_some() != application_content_rgb_b.is_some()
    {
        return Err(
            "--application-ready-socket, --application-app-id, and both \
             --application-content-rgb arguments must be supplied together"
                .into(),
        );
    }
    let socket = resolve_socket_endpoint(
        &socket.ok_or_else(|| "--socket is required".to_string())?,
        "Wayland",
    )?;
    let portal_socket = resolve_socket_endpoint(
        &portal_socket.ok_or_else(|| "--portal-socket is required".to_string())?,
        "private portal Wayland",
    )?;
    // Retain the RESOLVED endpoints, not a symlink spelling that could name a
    // different parent between this check and the bind.
    let control_socket = control_socket
        .as_deref()
        .map(|path| resolve_socket_endpoint(path, "control"))
        .transpose()?;
    let application_ready_socket = application_ready_socket
        .as_deref()
        .map(|path| resolve_socket_endpoint(path, "application-window readiness"))
        .transpose()?;
    // Every endpoint against every other. Written as one walk rather than a
    // comparison per pair, because four endpoints are six pairs and the pair
    // nobody remembers to add is two services quietly sharing one socket —
    // where the failure is not a refusal but a compositor answering the
    // wrong protocol on a path something else believes it owns.
    let endpoints: [(&str, Option<&Path>); 4] = [
        ("the Wayland socket", Some(socket.as_path())),
        ("private portal Wayland", Some(portal_socket.as_path())),
        ("the control socket", control_socket.as_deref()),
        (
            "application-window readiness",
            application_ready_socket.as_deref(),
        ),
    ];
    for (index, (label, endpoint)) in endpoints.iter().enumerate() {
        let Some(endpoint) = endpoint else {
            continue;
        };
        for (other_label, other) in endpoints.iter().skip(index.saturating_add(1)) {
            if *other == Some(*endpoint) {
                return Err(format!("{other_label} must not alias {label}"));
            }
        }
    }
    Ok(RunOptions {
        output,
        input: input.ok_or_else(|| "--input is required".to_string())?,
        socket,
        portal_socket,
        launcher_client,
        terminal_client,
        terminal_authority,
        control_socket,
        application_ready_socket,
        application_app_id,
        application_content_rgb_a,
        application_content_rgb_b,
    })
}

fn resolve_socket_endpoint(path: &Path, label: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("{label} socket path must be absolute"));
    }
    let name = path
        .file_name()
        .ok_or_else(|| format!("{label} socket path has no final name"))?;
    let parent = path
        .parent()
        .ok_or_else(|| format!("{label} socket path has no parent directory"))?;
    let parent = std::fs::canonicalize(parent).map_err(|error| {
        format!(
            "resolve {label} socket parent {}: {error}",
            parent.display()
        )
    })?;
    Ok(parent.join(name))
}

fn run_compositor(options: RunOptions) -> Result<(), String> {
    let socket_policy = session::SocketPolicy::for_authority(options.terminal_authority);
    let display_policy = if options.terminal_authority {
        session::application_policy()?;
        session::SocketPolicy::ApplicationSession
    } else {
        session::SocketPolicy::Private
    };
    // The image's table, immutable and builder-checked, read beside the
    // bus policy: one that is missing or malformed ends the start before
    // root is asked anything or a device is opened.
    let launcher_rows = if options.terminal_authority {
        launcher_table::load()?
    } else {
        Vec::new()
    };
    // Pin the root sender before framebuffer, listener, or input workers exist.
    let launches = if options.terminal_authority {
        launcher::LaunchBackend::Authority(authority::Launcher::connect()?)
    } else {
        launcher::LaunchBackend::Direct(launcher::LaunchProcesses::new(launcher::LaunchOptions {
            socket: options.socket.clone(),
            client: options
                .launcher_client
                .clone()
                .ok_or("missing direct launcher client")?,
            terminal: options
                .terminal_client
                .clone()
                .ok_or("missing direct terminal client")?,
        })?)
    };
    // Root's login state: the answer at connect, which the first frame
    // locks on, and the handle the lock surface's rows follow. The direct
    // profile has no authority and never locks.
    let (login, connected) = match &launches {
        launcher::LaunchBackend::Authority(authority) => {
            (Some(authority.login()), authority.connected())
        }
        launcher::LaunchBackend::Direct(_) => (None, None),
    };
    let task_launcher = launches.task_launcher();
    let backend = select_backend(&options.output, inspect_card)?;
    if let (OutputDevice::Card { card, .. }, Backend::Framebuffer(path)) =
        (&options.output, &backend)
    {
        eprintln!(
            "td-compositor: no DRM device at {}; driving {} instead",
            card.display(),
            path.display()
        );
    }
    let card = match &backend {
        Backend::Card(path) => Some(*path),
        Backend::Framebuffer(_) => None,
    };
    let limits = limits::Limits::read(Path::new("/proc"));
    let (mut runtime, flips, described) = match backend {
        Backend::Framebuffer(path) => {
            let framebuffer = Framebuffer::open(path)?;
            let described = describe_output("software", &framebuffer);
            (Runtime::new(framebuffer), None, described)
        }
        Backend::Card(path) => {
            let (kms, flips, lit) = drm::open_kms(path, limits.output_bytes)?;
            // Logged rather than fatal, as the flip marker is: the display
            // works whether or not the console took the line.
            if let Err(error) = announce_kms_ready(&mut std::io::stdout().lock(), &lit, &kms) {
                eprintln!("td-compositor: {error}");
            }
            let described = format!("{} {lit}", describe_output("kms", &kms));
            let diagnostic = kms.diagnostic_card();
            let mut runtime = Runtime::new(kms);
            if options.terminal_authority {
                runtime.diagnostic_card = diagnostic;
            }
            (runtime, Some(flips), described)
        }
    };
    let boot_tests = dmabuf::read_boot_tests(Path::new("/proc/cmdline"));
    let dmabuf_test_mode = boot_tests.vgem;
    let feedback = dmabuf_feedback(card, dmabuf_test_mode);
    let render = if options.terminal_authority
        && !dmabuf_test_mode
        && runtime.gpu_stats().is_some_and(|stats| !stats.disabled)
    {
        feedback.as_ref().and_then(|info| {
            match dmabuf::major_minor(u64::from_ne_bytes(info.device())) {
                (226, minor @ 128..=191) => Some(minor as u8),
                _ => None,
            }
        })
    } else {
        None
    };
    // The `dmabuf` control report is the test boot's alone, and only when
    // it names vgem's node.
    runtime.set_dmabuf_test_mode(dmabuf_test_mode && feedback.is_some());
    runtime.set_dmabuf_feedback(feedback);
    eprintln!("td-compositor: {limits}");
    runtime.set_limits(&limits);
    runtime.enable_attention(options.terminal_authority);
    runtime.set_text(text::load(
        env::var_os(face_file::SETTING).as_deref(),
        options.terminal_authority,
    ));
    runtime.set_launcher_authority(options.terminal_authority);
    runtime.set_desktop_launcher(
        task_launcher
            .as_ref()
            .map(authority::Launcher::desktop_programs),
    );
    if let launcher::LaunchBackend::Authority(authority) = &launches {
        runtime.set_launcher_table(launcher_rows);
        runtime.set_hostnames(authority.hostnames());
        runtime.set_application_outcome(authority.application());
        runtime.set_installed(authority.installed());
        if let Some(starter) = launches.task_launcher() {
            runtime.set_application_starter(starter);
        }
    }
    if let Some((((path, app_id), content_rgb_a), content_rgb_b)) = options
        .observer_socket(boot_tests.autotest)
        .zip(options.application_app_id.as_deref())
        .zip(options.application_content_rgb_a.as_deref())
        .zip(options.application_content_rgb_b.as_deref())
    {
        let observer =
            server::watch_application(path, app_id, content_rgb_a, content_rgb_b, socket_policy)?;
        runtime.watch_application_with_cursor(
            app_id.to_string(),
            observer.content_rgbs,
            observer.content_wake,
            observer.cursor_wake,
            observer.connection_live,
        )?;
    }
    // The KMS watchdog thread also keeps the frame clock's cursor deadlines.
    if flips.is_some() {
        runtime.set_clock_wake(&frame_clock::CLOCK_WAKE);
    }
    let runtime = Arc::new(Mutex::new(runtime));
    start_fence_waiter(&runtime)?;
    start_copy_workers(&runtime, render)?;
    // Before the first paint, so the flip it queues has a reader: a
    // completion that arrived first would wait in the card's queue, but a
    // reader that failed to start must stop the compositor before it draws.
    if let Some(flips) = flips {
        start_flip_threads(flips, &runtime)?;
    }
    // Watched before the first paint, so no later answer is missed; an
    // answer never locks.
    if let Some(login) = &login {
        runtime::watch_login(&runtime, login);
    }
    // Locked where root's `1a` answer at connect is enrolled or
    // unavailable (td-login/TOKEN-LOGIN.md, "Session lock"): the first
    // frame is then the lock surface, in every generation. The handle's
    // latest answer gives the rows only, and the first paint reads it
    // under the runtime's guard, so an answer stored after that read
    // reaches the watcher after this paint, never before it.
    runtime
        .lock()
        .map_err(|_| "runtime lock poisoned".to_string())?
        .first_paint(connected.as_ref(), login.as_ref())?;
    if options.terminal_authority {
        runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .initialize_backlight();
        if let Err(error) = session::watch_exits(
            &options.socket.with_file_name("application-exit"),
            Arc::clone(&runtime),
        ) {
            eprintln!("td-compositor: {error}");
        }
    }
    let inputs = input::start(&options.input, Arc::clone(&runtime), launches)?;
    // FATAL, like the Wayland listeners and unlike the status bar below. An
    // earlier draft reasoned from the bar — a session you can see beats one
    // that refused to start — and it was the wrong analogy: the bar is a
    // decoration, and this is an endpoint whose NAME the session hands to
    // every program it starts. `remove_stale` already clears a socket nobody
    // is answering, so the only way past it is a path something LIVE owns,
    // and carrying on there would advertise that path while somebody else
    // answered on it. A caller was then told, with authority, whatever the
    // incumbent said.
    if let Some(path) = options.control_socket.as_deref() {
        control::serve(
            path,
            Arc::clone(&runtime),
            socket_policy,
            task_launcher.clone(),
        )?;
    }
    // The writer every compositor-owned selection is served through, the VM
    // bridge's imported text and Print's picture. Reported, never fatal: a
    // session without it serves no selection of its own.
    match vm_bridge::start_clipboard_writer() {
        Ok(writer) => runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .clipboard_writer(Some(writer)),
        Err(error) => eprintln!("td-compositor: {error}"),
    }
    // Print's worker. It saves in the home folder only where this process
    // runs as the person it belongs to: the direct profile. The paired
    // compositor's account owns no such folder.
    let home = if options.terminal_authority {
        None
    } else {
        screenshot::home_folder(env::var_os("HOME"))
    };
    let saves = home.is_some();
    match screenshot::start(Arc::clone(&runtime), home) {
        Ok(jobs) => runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .enable_screenshots(jobs, saves),
        Err(error) => eprintln!("td-compositor: {error}"),
    }
    // The volume keys and the bar's field (DESIGN.md, "VOLUME"), in the
    // installed compositor alone, which the audio unit admits to the output;
    // a development or headless compositor has neither. Reported, never
    // fatal: without them the keys say there is no audio.
    if options.terminal_authority {
        if let Err(error) = audio::start(&runtime, Path::new(audio::SOCKET)) {
            eprintln!("td-compositor: audio control unavailable: {error}");
        }
    }
    if let Err(error) = vm_bridge::start(Arc::clone(&runtime), task_launcher) {
        eprintln!("td-compositor: VM bridge unavailable: {error}");
    }
    // Reported, never fatal: a compositor without a clock is worth more
    // than no compositor.
    if let Err(error) = bar::start(
        Arc::clone(&runtime),
        PathBuf::from("/proc"),
        PathBuf::from("/sys"),
    ) {
        eprintln!("td-compositor: {error}");
    }
    eprintln!("td-compositor: {described} inputs={inputs}");
    server::serve(
        &options.socket,
        &options.portal_socket,
        runtime,
        display_policy,
    )
}

/// What `zwp_linux_dmabuf_v1` names, decided once at start: the driven
/// card's render node, or vgem's in a test boot (`test_mode`, which the
/// caller reads once from the command line). With no render node, or a
/// format table td could not make, the global is not advertised and
/// clients use shm; either is reported, never fatal.
fn dmabuf_feedback(card: Option<&Path>, test_mode: bool) -> Option<Arc<dmabuf::Feedback>> {
    let Some(device) = dmabuf::render_node(Path::new("/sys"), card, test_mode) else {
        eprintln!("td-compositor: no render node to name; zwp_linux_dmabuf_v1 not advertised");
        return None;
    };
    let (major, minor) = dmabuf::major_minor(device);
    match dmabuf::Feedback::new(device) {
        Ok(feedback) => {
            let source = if test_mode { "vgem" } else { "card" };
            eprintln!(
                "td-compositor: zwp_linux_dmabuf_v1 names {source} render node {major}:{minor}"
            );
            Some(Arc::new(feedback))
        }
        Err(error) => {
            eprintln!("td-compositor: zwp_linux_dmabuf_v1 not advertised: {error}");
            None
        }
    }
}

/// One line for the startup diagnostic: the backend's kind, geometry, and
/// what it can put on glass as DRM fourccs. The formats are a property of the
/// BACKEND rather than of td, so fbdev and KMS on one machine may differ, and
/// the list is the first thing to look at when a format is refused.
fn describe_output(kind: &str, backend: &dyn OutputBackend) -> String {
    let size = backend.dimensions();
    let scanout: Vec<String> = backend
        .supported_formats()
        .iter()
        .map(|format| {
            let code = format.code();
            // A fourcc that is not four printable characters is still a
            // number worth reading, and hex is the form every DRM header
            // writes it in.
            std::str::from_utf8(&code)
                .map(String::from)
                .unwrap_or_else(|_| format!("{:#010x}", u32::from_le_bytes(code)))
        })
        .collect();
    format!(
        "{kind} output {}x{} stride={} scanout={}",
        size.width,
        size.height,
        backend.target_stride(),
        scanout.join(",")
    )
}

/// The KMS backend's boot evidence, printed once the modeset `open_kms` made
/// has answered: what it lit, and the geometry the runtime renders at.
fn announce_kms_ready(
    out: &mut impl Write,
    lit: &str,
    backend: &dyn OutputBackend,
) -> Result<(), String> {
    let size = backend.dimensions();
    let line = format!(
        "\nTD-COMPOSITOR-KMS-READY {lit} output={}x{} stride={}\n",
        size.width,
        size.height,
        backend.target_stride()
    );
    write_marker(out, &line)
}

/// One write that begins a line of its own. Run outside td-svc's capture,
/// the console is shared with unbuffered stderr, this process's and
/// others', whose fragments need not end a line, and the boot check reads
/// a marker only at a line's start; under `[wayland]`'s capture the
/// newline costs one empty line.
fn write_marker(out: &mut impl Write, line: &str) -> Result<(), String> {
    out.write_all(line.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|error| format!("write boot marker: {error}"))
}

/// The first page flip the runtime accepted as on glass, printed once. The
/// cookie is the completion's own `user_data`, carried back by the kernel.
fn announce_first_flip(out: &mut impl Write, frame: output::FrameId) -> Result<(), String> {
    let line = format!(
        "\nTD-COMPOSITOR-FLIP-OK cookie={:#x} flip=ok\n",
        frame.cookie()
    );
    write_marker(out, &line)
}

/// How often the watchdog looks at the frame in flight. A fifth of the
/// deadline, so a stalled flip is recovered within 1.2 deadlines at worst.
const FLIP_WATCHDOG_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

/// The KMS backend's two threads: one blocks on the card for completions
/// and delivers each, with its vblank stamp for the frame clock, under the
/// runtime lock; the other bounds the wait for a completion that never
/// comes, and commits a staged cursor change at the frame clock's
/// deadline.
///
/// An error from either ends the process. The reader's are a card it cannot
/// read and a completion the runtime cannot place; the watchdog's is a
/// recovery that failed several ticks in a row. Each means the compositor
/// can no longer learn when a frame reached the screen, so it can never
/// queue another and would stand frozen while looking alive. Exiting hands
/// the display back to the supervisor, and the kernel releases mastership
/// with the descriptors. A failed PAINT is not among them: it stays owed.
///
/// The reader also prints the boot's flip marker, once, after the first
/// completion the runtime accepts, and outside the runtime lock. A marker it
/// cannot write is logged, not fatal: the display is working.
/// The fence waiter (`fence.rs`), before any client connects. An error
/// from it ends the process, as the flip reader's does: a compositor that
/// can no longer learn that a fence signalled would hold every such commit
/// to its bound while looking alive.
fn start_fence_waiter(runtime: &Arc<Mutex<Runtime>>) -> Result<(), String> {
    let (reader, writer) = fence::wake_pipe()?;
    runtime
        .lock()
        .map_err(|_| "runtime lock poisoned".to_string())?
        .set_fence_wake(writer);
    let waited = Arc::clone(runtime);
    std::thread::Builder::new()
        .name("td-fence-waiter".into())
        .spawn(move || {
            if let Err(error) = fence::run_waiter(waited, reader) {
                eprintln!("td-compositor: fence waiter: {error}");
                process::exit(1);
            }
        })
        .map_err(|error| format!("start the fence waiter: {error}"))?;
    Ok(())
}

/// The copy workers' starter (`copier.rs`), before any client connects:
/// each client with a dmabuf surface gets a worker and a helper beside this
/// executable when its first copy is queued. An executable td cannot
/// locate leaves dmabuf surfaces their placeholder, logged, rather than
/// stopping the compositor.
fn start_copy_workers(runtime: &Arc<Mutex<Runtime>>, render: Option<u8>) -> Result<(), String> {
    match copier::process_workers(runtime, render) {
        Ok(workers) => runtime
            .lock()
            .map_err(|_| "runtime lock poisoned".to_string())?
            .set_copy_workers(workers),
        Err(error) => eprintln!("td-compositor: no dmabuf copies: {error}"),
    }
    Ok(())
}

fn start_flip_threads(
    mut flips: drm::FlipEvents,
    runtime: &Arc<Mutex<Runtime>>,
) -> Result<(), String> {
    let completions = Arc::clone(runtime);
    std::thread::Builder::new()
        .name("td-kms-flips".into())
        .spawn(move || {
            let mut announced = false;
            loop {
                let delivered = flips.next().and_then(|completion| {
                    let mut runtime = completions
                        .lock()
                        .map_err(|_| "runtime lock poisoned".to_string())?;
                    let valid = runtime.output_event_at(
                        output::OutputEvent::Presented(completion.frame),
                        Some((completion.vblank, completion.read_at)),
                    )?;
                    Ok(valid.then_some(completion.frame))
                });
                match delivered {
                    Ok(Some(frame)) if !announced => {
                        announced = true;
                        if let Err(error) =
                            announce_first_flip(&mut std::io::stdout().lock(), frame)
                        {
                            eprintln!("td-compositor: {error}");
                        }
                    }
                    Ok(_) => {}
                    Err(error) => {
                        eprintln!("td-compositor: page-flip completion: {error}");
                        process::exit(1);
                    }
                }
            }
        })
        .map_err(|error| format!("start the page-flip reader: {error}"))?;
    let watched = Arc::clone(runtime);
    std::thread::Builder::new()
        .name("td-kms-watchdog".into())
        .spawn(move || {
            let mut tick = std::time::Instant::now();
            loop {
                // The watchdog's tick, or the frame clock's cursor deadline
                // when that is sooner. The wake is never held with the lock.
                tick = match tick.checked_add(FLIP_WATCHDOG_INTERVAL) {
                    Some(next) => next,
                    // A clock at its end: pace by sleeping rather than spin.
                    None => {
                        std::thread::sleep(FLIP_WATCHDOG_INTERVAL);
                        std::time::Instant::now()
                    }
                };
                let checked = loop {
                    frame_clock::CLOCK_WAKE.wait(tick);
                    let mut runtime = match watched.lock() {
                        Ok(runtime) => runtime,
                        Err(_) => break Err("runtime lock poisoned".to_string()),
                    };
                    let now = std::time::Instant::now();
                    runtime.frame_clock_tick(now);
                    if now >= tick {
                        let checked = runtime.output_watchdog(now);
                        runtime.display_idle_tick(now);
                        tick = now;
                        break checked;
                    }
                };
                if let Err(error) = checked {
                    eprintln!("td-compositor: page-flip watchdog: {error}");
                    process::exit(1);
                }
            }
        })
        .map_err(|error| format!("start the page-flip watchdog: {error}"))?;
    Ok(())
}

fn selftest() -> Result<(), String> {
    let mut payload = wire::Builder::new();
    payload.u32(7);
    let mut encoded = payload.message(1, 0)?;
    let message =
        wire::take(&mut encoded)?.ok_or_else(|| "wire selftest emitted no message".to_string())?;
    let mut cursor = wire::Cursor::new(&message.payload);
    if message.object != 1 || message.opcode != 0 || cursor.u32()? != 7 {
        return Err("wire selftest did not round-trip".into());
    }
    cursor.finish()?;

    let mut scene = scene::Scene::new();
    scene.commit(
        scene::SurfaceKey {
            client: 1,
            object: 2,
        },
        buffer::Surface::from_shm_pixels(1, 1, vec![1, 2, 3, 0], scene::SHM_XRGB8888)?,
    )?;
    // Tall enough to have a tiling area beneath the status bar AND a client
    // area beneath the tile's title band: a frame the size of either is all
    // decoration and no client, and this is the check that says so.
    let height = scene::least_output_height(4);
    let mut frame = vec![0; 4 * height * 4];
    scene.render(&mut frame, 4, height, 4 * 4);
    if !frame.as_chunks::<4>().0.contains(&[1, 2, 3, 0]) {
        return Err("renderer selftest did not copy its surface".into());
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "TD-COMPOSITOR-SELFTEST-OK")
        .map_err(|e| format!("write compositor selftest marker: {e}"))?;
    Ok(())
}

fn run(args: &[String]) -> Result<(), String> {
    let command = args.first().ok_or_else(usage)?;
    match command.as_str() {
        "probe-terminal-authority" => {
            if args.len() != 1 {
                return Err(usage());
            }
            let admission = allocation::Alloc::UNLIMITED;
            session::probe_terminal_authority(&admission)
        }
        "run" => run_compositor(parse_run(args.get(1..).ok_or_else(usage)?)?),
        "headless" => headless::run(args.get(1..).ok_or_else(usage)?, std::io::stdin()),
        "probe" => {
            let socket = args.get(1).ok_or_else(usage)?;
            if args.get(2).is_some() {
                return Err(usage());
            }
            server::probe(Path::new(socket))
        }
        "probe-application" => {
            let socket = args.get(1).ok_or_else(usage)?;
            let app_id = args.get(2).ok_or_else(usage)?;
            let content_rgb_a = args.get(3).ok_or_else(usage)?;
            let content_rgb_b = args.get(4).ok_or_else(usage)?;
            let quiet = match args.get(5).map(String::as_str) {
                None => false,
                Some("--quiet") => true,
                Some(_) => return Err(usage()),
            };
            if args.get(6).is_some() {
                return Err(usage());
            }
            let line =
                server::probe_application(Path::new(socket), app_id, content_rgb_a, content_rgb_b)?;
            if quiet {
                return Ok(());
            }
            let mut out = std::io::stdout().lock();
            out.write_all(line.as_bytes())
                .map_err(|error| format!("write application evidence: {error}"))?;
            out.flush()
                .map_err(|error| format!("flush application evidence: {error}"))
        }
        "selftest" => {
            if args.get(1).is_some() {
                return Err(usage());
            }
            selftest()
        }
        _ => Err(usage()),
    }
}

/// The demo client's two run flags. td-term spells the same two the same
/// way, so a launcher builds either command from one pair of paths.
fn parse_run_flags(args: &[String]) -> Result<(PathBuf, PathBuf), String> {
    let mut socket = None;
    let mut ready_socket = None;
    let mut index = 0;
    while index < args.len() {
        let flag = args
            .get(index)
            .ok_or_else(|| "missing run flag".to_string())?;
        let value = args
            .get(index + 1)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        match flag.as_str() {
            "--socket" if socket.is_none() => socket = Some(PathBuf::from(value)),
            "--ready-socket" if ready_socket.is_none() => ready_socket = Some(PathBuf::from(value)),
            "--socket" | "--ready-socket" => return Err(format!("duplicate flag '{flag}'")),
            _ => return Err(format!("unrecognised argument '{flag}'")),
        }
        index += 2;
    }
    Ok((
        socket.ok_or_else(|| "--socket is required".to_string())?,
        ready_socket.ok_or_else(|| "--ready-socket is required".to_string())?,
    ))
}

fn parse_client_run(args: &[String]) -> Result<client::Options, String> {
    let (socket, ready_socket) = parse_run_flags(args)?;
    Ok(client::Options {
        socket,
        ready_socket,
    })
}

/// Where `td-ctl` looks for the session it is driving. An environment
/// variable rather than a fixed path, for the reason `WAYLAND_DISPLAY` is
/// one: the socket belongs to a session, and a machine can have a session
/// whose runtime directory is not the one a constant would name.
const CONTROL_SOCKET_ENV: &str = "TD_CONTROL_SOCKET";

/// `td-ctl`'s outcome for one argument vector. An argument that is not
/// UTF-8 is the caller's mistake, so it is a refusal (exit 2) like any other
/// wrong request, not the "session unavailable" status (exit 1) that the
/// shared handler in `main` gives the other personalities' failures.
fn control_outcome(args: &[OsString]) -> Result<(), control::ControlFailure> {
    let args = utf8_args(args).map_err(control::ControlFailure::Refused)?;
    let admission = allocation::Alloc::UNLIMITED;
    run_control(&admission, &args)
}

/// `td-ctl`: one request, one answer, exit.
///
/// The request is parsed HERE as well as by the compositor. Not a duplicate
/// check — it is the same parser — but it is what lets a typo be answered
/// without a session to answer it, which is the difference between `td-ctl`
/// being usable over ssh into a machine whose compositor has died and it
/// being a program that reports a socket error for a misspelt verb.
fn run_control(
    admission: &allocation::Alloc,
    args: &[String],
) -> Result<(), control::ControlFailure> {
    let mut request_words = args;
    let mut socket = None;
    if args.first().is_some_and(|flag| flag == "--socket") {
        let value = args.get(1).ok_or_else(|| {
            control::ControlFailure::Refused("--socket requires a value".to_string())
        })?;
        socket = Some(PathBuf::from(value));
        request_words = args.get(2..).unwrap_or_default();
    }
    let line = request_words.join(" ");
    if line.is_empty() || line == "help" || line == "--help" {
        return say(&control::help());
    }
    // Refused rather than unreachable: the request is wrong wherever it was
    // read, and a script branching on the status wants "fix the command"
    // separated from "there is no compositor".
    let request = control::Request::parse_in(admission, &line).map_err(|why| {
        if why.is_empty() {
            control::ControlFailure::OutOfMemory
        } else {
            control::ControlFailure::Refused(why)
        }
    })?;
    let socket = match socket {
        Some(socket) => socket,
        None => env::var_os(CONTROL_SOCKET_ENV)
            .map(PathBuf::from)
            .ok_or_else(|| {
                control::ControlFailure::Unreachable(format!(
                    "no control socket: set {CONTROL_SOCKET_ENV} or pass --socket"
                ))
            })?,
    };
    if request == control::Request::Capture {
        return say_bytes(&control::ask_capture(admission, &socket)?);
    }
    if request == control::Request::Observe {
        return say(&control::ask_observe(admission, &socket)?);
    }
    let body = control::ask_in(admission, &socket, request)?;
    say(&body)
}

/// Write to stdout without panicking. `print!` panics when the write fails and
/// this crate is `panic = "abort"` in release, so `td-ctl layout | head -1`
/// would abort rather than report — and a control client that dies on a closed
/// pipe is worse than one that says it could not write. The failure is
/// UNREACHABLE rather than a refusal: the compositor answered, and what went
/// wrong is on this side of it.
fn say(text: &str) -> Result<(), control::ControlFailure> {
    say_bytes(text.as_bytes())
}

fn say_bytes(bytes: &[u8]) -> Result<(), control::ControlFailure> {
    let mut out = std::io::stdout().lock();
    out.write_all(bytes)
        .and_then(|()| out.flush())
        .map_err(|error| {
            control::ControlFailure::Unreachable(format!("write control output: {error}"))
        })
}

fn run_client(args: &[String]) -> Result<(), client::ClientRunFailure> {
    let command = args.first().ok_or_else(client_usage)?;
    match command.as_str() {
        "run" => client::run(&parse_client_run(args.get(1..).ok_or_else(client_usage)?)?),
        "probe" => {
            let socket = args.get(1).ok_or_else(client_usage)?;
            if args.get(2).is_some() {
                return Err(client_usage().into());
            }
            client::probe(Path::new(socket)).map_err(Into::into)
        }
        "selftest" => {
            let shared_network = match (args.get(1).map(String::as_str), args.get(2)) {
                (None, None) => false,
                (Some("--shared-network"), None) => true,
                _ => return Err(client_usage().into()),
            };
            client::selftest(shared_network)
        }
        _ => Err(client_usage().into()),
    }
}

fn main() {
    // Bytes, not text: `env::args()` panics on a non-UTF-8 argument. Each
    // personality decides what must be UTF-8.
    let mut argv = env::args_os();
    let executable = argv
        .next()
        .map(|word| word.to_string_lossy().into_owned())
        .unwrap_or_default();
    let args: Vec<OsString> = argv.collect();
    let jail_fixture =
        env::var_os("FLATPAK_ID").as_deref() == Some(client::JAIL_FIXTURE_ID.as_ref());
    let personality = Personality::of(&executable, jail_fixture).for_args(&args);
    let result = match personality {
        Personality::Compositor => utf8_args(&args).and_then(|args| run(&args)),
        Personality::Demo => match utf8_args(&args) {
            Err(error) => Err(error),
            Ok(args) => match run_client(&args) {
                Ok(()) => Ok(()),
                Err(error) => {
                    eprintln!("{}: {}", personality.program(), error.message());
                    process::exit(error.exit_code());
                }
            },
        },
        // td-ctl's vocabulary is text; `control_outcome` decides that for
        // this personality, and a word that cannot be a request is refused
        // the way any wrong request is.
        Personality::Control => match control_outcome(&args) {
            Ok(()) => Ok(()),
            Err(error) => {
                eprintln!("{}: {}", personality.program(), error.message());
                process::exit(error.exit_code());
            }
        },
    };
    if let Err(error) = result {
        eprintln!("{}: {error}", personality.program());
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_authority_probe_belongs_to_the_compositor_personality() {
        let result = run(&["probe-terminal-authority".into()]);
        assert_ne!(
            result,
            Err(usage()),
            "the image command must reach the probe"
        );
        assert_eq!(
            run(&["probe-terminal-authority".into(), "extra".into()]),
            Err(usage())
        );
    }

    /// The terminal is its own program now; its installer subcommand is not
    /// a word the compositor answers.
    #[test]
    fn the_compositor_no_longer_serves_the_terminal() {
        assert_eq!(run(&["terminfo".into(), "/x".into()]), Err(usage()));
        assert!(!usage().contains("terminfo"));
        assert!(Personality::of("/bin/td-term", false) == Personality::Compositor);
    }

    #[test]
    fn a_non_utf8_control_argument_is_a_refusal_not_an_unavailable_session() {
        use std::os::unix::ffi::OsStringExt;
        let refused = run_control(
            &allocation::Alloc::new(0),
            &["layout".into(), "extra".into()],
        )
        .unwrap_err();
        assert_eq!(refused.exit_code(), 1);
        assert_eq!(refused.message(), "out of memory");
        let raw = OsString::from_vec(vec![b'w', b'i', b'n', 0xff]);
        let error = control_outcome(&[raw]).expect_err("a non-UTF-8 word is no request");
        assert_eq!(error.exit_code(), 2, "{}", error.message());
        assert!(error.message().contains("not UTF-8"), "{}", error.message());
    }

    #[test]
    fn the_three_names_pick_the_three_programs() {
        // Installed symlinks select by basename; only the exact fixture entry
        // also uses its authenticated application identity.
        for (name, personality) in [
            ("td-compositor", Personality::Compositor),
            ("td-ui-demo", Personality::Demo),
            ("td-ctl", Personality::Control),
        ] {
            // The name a personality PRINTS itself as has to be the name that
            // selects it, or a diagnostic names a program the reader cannot
            // run. Every one of the three, since the loop is the check.
            assert_eq!(personality.program(), name);
            assert!(Personality::of(&format!("/bin/{name}"), false) == personality);
        }
        assert!(Personality::of("/bin/td-ctl", false) == Personality::Control);
        assert!(Personality::of("td-ctl", false) == Personality::Control);
        let test = [OsString::from("gpu-selftest")];
        assert_eq!(
            Personality::Compositor.for_args(&test),
            Personality::Control
        );
        assert_eq!(Personality::Demo.for_args(&test), Personality::Demo);
        assert!(
            Personality::of("/td/store/x-td-compositor/bin/td-ctl", false) == Personality::Control
        );
        assert!(Personality::of("/bin/td-ctl", true) == Personality::Control);
        // A name that merely contains one is not that one, here as elsewhere:
        // the control client must not be selected by `td-ctlx` or by a
        // `td-ctl` that is only the tail of a longer name.
        assert!(Personality::of("/bin/td-ctlx", false) == Personality::Compositor);
        assert!(Personality::of("/bin/xtd-ctl", false) == Personality::Compositor);
        assert!(Personality::of("/bin/td-ui-demo", false) == Personality::Demo);
        assert!(Personality::of("/bin/td-compositor", false) == Personality::Compositor);
        assert!(Personality::of(client::JAIL_FIXTURE_ENTRY, true) == Personality::Demo);
        assert!(Personality::of("/bin/td-compositor", true) == Personality::Compositor);
        assert!(Personality::of("/bin/td-ui-demo", true) == Personality::Demo);
        // An unknown name is the compositor.
        assert!(Personality::of("/bin/something-else", false) == Personality::Compositor);
        assert!(Personality::of("", false) == Personality::Compositor);
        // A name that merely CONTAINS one is not that one.
        assert!(Personality::of("/bin/td-ui-demox", false) == Personality::Compositor);
        assert!(Personality::of("/bin/td-ui-demo/", false) == Personality::Demo);
        for personality in [
            Personality::Compositor,
            Personality::Demo,
            Personality::Control,
        ] {
            assert_eq!(Personality::of(personality.program(), false), personality);
        }
    }

    #[test]
    fn native_launcher_commands_round_trip_through_the_client_parser() {
        let launch = launcher::LaunchOptions {
            socket: PathBuf::from("/run/user/1000/wayland-0"),
            client: PathBuf::from("/bin/td-ui-demo"),
            terminal: PathBuf::from("/bin/td-term"),
        };
        let (program, arguments, ready_socket) =
            launcher::launch_command(&launch, launcher::LaunchRequest::UiDemo, 7).unwrap();
        let arguments: Vec<String> = arguments
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect();
        assert_eq!(program, launch.client);
        assert_eq!(arguments.first().map(String::as_str), Some("run"));
        let parsed = parse_client_run(arguments.get(1..).unwrap()).unwrap();
        assert_eq!(parsed.socket, launch.socket);
        assert_eq!(
            parsed.ready_socket.parent(),
            Some(Path::new("/run/user/1000"))
        );
        assert_eq!(ready_socket.parent(), Some(Path::new("/run/user/1000")));
        let ready_name = parsed.ready_socket.file_name().unwrap().to_string_lossy();
        assert!(ready_name.starts_with("td-launcher-"));
        assert!(ready_name.ends_with("-7.ready"));

        // An ordinary terminal keeps the two common flags, and the task
        // terminal adds one terminal-only absolute directory. td-term is its
        // own program, so its argv is pinned here as the words td-term's
        // `run` parses.
        let (program, arguments, ready_socket) =
            launcher::launch_command(&launch, launcher::LaunchRequest::Terminal, 8).unwrap();
        assert_eq!(program, launch.terminal);
        let arguments: Vec<String> = arguments
            .into_iter()
            .map(|argument| argument.into_string().unwrap())
            .collect();
        assert_eq!(arguments.first().map(String::as_str), Some("run"));
        let parsed = parse_client_run(arguments.get(1..).unwrap()).unwrap();
        assert_eq!(parsed.socket, launch.socket);
        assert_eq!(parsed.ready_socket, ready_socket);
        // The usage string is hand-written and the parser is not, so the
        // thing that can drift is what it TELLS an operator.
        let flags = "run --socket PATH --ready-socket PATH";
        assert!(client_usage().contains(flags), "{}", client_usage());
    }
}

#[cfg(test)]
#[cfg(not(feature = "target-recipe"))]
mod confinement {
    const IMPORTERS: &[(&str, &str)] = &[(
        "import-unifont.rs",
        include_str!("../tools/import-unifont.rs"),
    )];
    const MAIN: &str = include_str!("main.rs");
    const SHARED_SHA256: &str = include_str!("../../engine/src/sha256.rs");
    const SYS: &str = include_str!("sys.rs");
    const SCM: &str = include_str!("../../td-secret/src/scm.rs");
    const DRM: &str = include_str!("drm.rs");
    const AUTHORITY_FINGERPRINT: u64 = 0xb86645d77100afa9;
    const AUTH_SYS_FINGERPRINT: u64 = 0x586a2f9a37d9bcee;
    const AUTH_CHANNEL_FINGERPRINT: u64 = 0xdf20e4130b2d96e2;
    const AUTHORITY: &str = include_str!("authority.rs");
    const AUTH_CHANNEL: &str = include_str!("../../td-authd/src/channel.rs");
    const AUTH_SYS: &str = include_str!("../../td-authd/src/sys.rs");

    /// Sources another crate owns, mounted by path rather than kept in src.
    const MOUNTED: &[&str] = &[
        "desktop_wire.rs",
        "allocation.rs",
        "app_policy.rs",
        "atlas.rs",
        "copy_wire.rs",
        "coverage.rs",
        "crc32.rs",
        "sha256.rs",
        "deflate.rs",
        "face.rs",
        "device.rs",
        "face_file.rs",
        "font_search.rs",
        "filter.rs",
        "font.rs",
        "font_data.rs",
        "entry_names.rs",
        "link.rs",
        "link_table.rs",
        "reportable.rs",
        "wire.rs",
        "proc_status.rs",
        "job_name.rs",
        "keymap.rs",
        "gregorian.rs",
        "gzip.rs",
        "math.rs",
        "png_encode.rs",
        "psf2.rs",
        "scm.rs",
        "secret_memory.rs",
        "sfnt.rs",
        "style.rs",
        "temp_dir.rs",
        "timezone.rs",
        "workload_accounts.rs",
    ];

    const OTHER: &[(&str, &str)] = &[
        (
            "app_policy.rs",
            include_str!("../../td-busd/src/app_policy.rs"),
        ),
        ("atlas.rs", include_str!("../../td-coverage/src/atlas.rs")),
        ("attention.rs", include_str!("attention.rs")),
        ("audio.rs", include_str!("audio.rs")),
        ("authority.rs", AUTHORITY),
        ("bar.rs", include_str!("bar.rs")),
        ("buffer.rs", include_str!("buffer.rs")),
        ("client.rs", include_str!("client.rs")),
        ("client_resources.rs", include_str!("client_resources.rs")),
        ("clock.rs", include_str!("clock.rs")),
        ("commit.rs", include_str!("commit.rs")),
        ("configure.rs", include_str!("configure.rs")),
        ("conn.rs", include_str!("conn.rs")),
        ("control.rs", include_str!("control.rs")),
        ("copier.rs", include_str!("copier.rs")),
        (
            "copy_wire.rs",
            include_str!("../../td-dmabuf-copy/src/wire.rs"),
        ),
        (
            "coverage.rs",
            include_str!("../../td-coverage/src/coverage.rs"),
        ),
        ("math.rs", include_str!("../../td-coverage/src/std_math.rs")),
        ("crc32.rs", include_str!("../../engine/src/crc32.rs")),
        ("sha256.rs", SHARED_SHA256),
        (
            "deflate.rs",
            include_str!("../../td-inflate/src/deflate.rs"),
        ),
        ("desktop.rs", include_str!("desktop.rs")),
        ("desktop_viewport.rs", include_str!("desktop_viewport.rs")),
        (
            "desktop_wire.rs",
            include_str!("../../td-desktop-protocol/src/wire.rs"),
        ),
        ("display.rs", include_str!("display.rs")),
        ("dmabuf.rs", include_str!("dmabuf.rs")),
        ("drm.rs", include_str!("drm.rs")),
        ("fence.rs", include_str!("fence.rs")),
        ("face.rs", include_str!("../../td-coverage/src/face.rs")),
        ("face_file.rs", include_str!("../../td-ui/src/face_file.rs")),
        (
            "font_search.rs",
            include_str!("../../td-widgets/src/font_search.rs"),
        ),
        ("filter.rs", include_str!("../../td-widgets/src/filter.rs")),
        ("font.rs", include_str!("../../td-widgets/src/font.rs")),
        (
            "font_data.rs",
            include_str!("../../td-widgets/src/font_data.rs"),
        ),
        ("frame_clock.rs", include_str!("frame_clock.rs")),
        ("framebuffer.rs", include_str!("framebuffer.rs")),
        ("gpu.rs", include_str!("gpu.rs")),
        (
            "gregorian.rs",
            include_str!("../../td-calendar/src/gregorian.rs"),
        ),
        ("gzip.rs", include_str!("../../td-inflate/src/gzip.rs")),
        ("allocation.rs", include_str!("../../td-alloc/src/lib.rs")),
        ("headless.rs", include_str!("headless.rs")),
        ("help.rs", include_str!("help.rs")),
        ("input.rs", include_str!("input.rs")),
        ("job_name.rs", include_str!("../../td-jobs/src/name.rs")),
        ("keyboard.rs", include_str!("keyboard.rs")),
        ("keymap.rs", include_str!("../../td-keyboard/keymap.rs")),
        ("launcher.rs", include_str!("launcher.rs")),
        ("launcher_table.rs", include_str!("launcher_table.rs")),
        ("layout.rs", include_str!("layout.rs")),
        ("ledger.rs", include_str!("ledger.rs")),
        ("limits.rs", include_str!("limits.rs")),
        ("open_with.rs", include_str!("open_with.rs")),
        ("output.rs", include_str!("output.rs")),
        ("png_encode.rs", include_str!("../../td-png/src/encode.rs")),
        ("pointer.rs", include_str!("pointer.rs")),
        ("positioner.rs", include_str!("positioner.rs")),
        (
            "proc_status.rs",
            include_str!("../../td-ui/src/proc_status.rs"),
        ),
        (
            "entry_names.rs",
            include_str!("../../td-term/src/entry_names.rs"),
        ),
        ("link.rs", include_str!("../../td-mux-core/src/link.rs")),
        (
            "link_table.rs",
            include_str!("../../td-mux-core/src/link_table.rs"),
        ),
        (
            "reportable.rs",
            include_str!("../../td-vt/src/reportable.rs"),
        ),
        ("quit_target.rs", include_str!("quit_target.rs")),
        ("runtime.rs", include_str!("runtime.rs")),
        ("desktop_prompt.rs", include_str!("desktop_prompt.rs")),
        ("desktop_tools.rs", include_str!("desktop_tools.rs")),
        ("scene.rs", include_str!("scene.rs")),
        ("screenshot.rs", include_str!("screenshot.rs")),
        ("seat_queue.rs", include_str!("seat_queue.rs")),
        ("secret_client.rs", include_str!("secret_client.rs")),
        (
            "secret_memory.rs",
            include_str!("../../td-secret/src/memory.rs"),
        ),
        ("server.rs", include_str!("server.rs")),
        ("session.rs", include_str!("session.rs")),
        ("scm.rs", SCM),
        ("psf2.rs", include_str!("../../td-font/src/psf2.rs")),
        ("sfnt.rs", include_str!("../../td-font/src/sfnt.rs")),
        ("socket.rs", include_str!("socket.rs")),
        ("style.rs", include_str!("../../td-font/src/style.rs")),
        ("device.rs", include_str!("../../td-fs/src/device.rs")),
        ("temp_dir.rs", include_str!("../../td-fs/src/temp_dir.rs")),
        ("text.rs", include_str!("text.rs")),
        ("timezone.rs", include_str!("../../td-civil/src/tzif.rs")),
        ("ui.rs", include_str!("ui.rs")),
        ("update_status.rs", include_str!("update_status.rs")),
        ("vm_bridge.rs", include_str!("vm_bridge.rs")),
        ("vm_wire.rs", include_str!("vm_wire.rs")),
        ("wire.rs", include_str!("../../td-widgets/src/wire.rs")),
        (
            "workload_accounts.rs",
            include_str!("../../engine/src/workload_accounts.rs"),
        ),
    ];

    /// A module's source with its test module removed. Anchored on the test
    /// MODULE and not on `#[cfg(test)]` alone, since a crate gates individual
    /// constants, imports and helpers that way too and the first of those
    /// would truncate a scan to nothing.
    ///
    /// A missing anchor PANICS rather than falling back to the whole file:
    /// every caller below counts something its own test module also spells,
    /// so a silent fallback would not loosen these scans — it would invert
    /// them, and they would pass by seeing the test that proves the opposite.
    fn production(source: &str) -> &str {
        let Some((production, _)) = source.split_once("\n#[cfg(test)]\nmod tests {") else {
            panic!("a scanned module has no test module to cut at")
        };
        production
    }

    fn occurrences(source: &str, needle: &str) -> usize {
        source.match_indices(needle).count()
    }

    /// Braces and commas go with the whitespace, because `use crate::{sys as
    /// raw};` squeezes to something no ungrouped form matches — and the alias
    /// it introduces is then invisible to the caller scan as well.
    fn squeezed(source: &str) -> String {
        source
            .chars()
            .filter(|c| !c.is_whitespace() && !matches!(c, '{' | '}' | ','))
            .collect()
    }

    /// td-term names its own window's app id; the authority probe recognises
    /// the terminal by it, so the compositor's copy is pinned to it.
    #[test]
    fn the_authority_probe_names_the_app_id_td_term_sets() {
        let app = include_str!("../../td-term/src/app.rs");
        let app_id = format!(
            "const APP_ID: &str = \"{}\";",
            crate::session::TERMINAL_APP_ID
        );
        assert!(app.contains(&app_id), "td-term no longer spells {app_id}");
    }

    /// The build constant that offers the disk proofs is td-authd's that
    /// decodes them: one value, so neither can drift (td-authd/DESIGN.md
    /// amendment 10). Item 9 lifts both together.
    #[test]
    fn disk_proofs_are_offered_exactly_where_root_decodes_them() {
        let storage = include_str!("../../td-authd/src/storage.rs");
        let login = include_str!("../../td-authd/src/login.rs");
        let client = include_str!("secret_client.rs");
        let input = include_str!("input.rs");
        let once = |source: &str, line: &str| source.matches(line).count() == 1;
        assert!(once(
            storage,
            "pub(crate) const OPERATIONS: bool = cfg!(test);"
        ));
        assert!(once(
            login,
            "[11, proof, rest @ ..] if crate::storage::OPERATIONS =>"
        ));
        assert!(once(
            client,
            "pub(crate) const DISK_PROOFS: bool = cfg!(test);"
        ));
        assert!(once(input, "crate::secret_client::DISK_PROOFS"));
        assert!(once(input, "if !protected || !self.disk_proofs() {"));
    }

    #[test]
    fn private_authority_startup_and_shared_transport_have_one_owner() {
        let fingerprint = |source: &str| {
            source.bytes().fold(0xcbf29ce484222325u64, |hash, byte| {
                (hash ^ byte as u64).wrapping_mul(0x100000001b3)
            })
        };
        assert_eq!(
            fingerprint(include_str!("../../td-authd/src/consent.rs")),
            0xede012a7ed96509f,
            "shared consent changed: reconcile td-secret's lib.rs, td-authd's confinement test and this pin"
        );
        assert_eq!(fingerprint(AUTHORITY), AUTHORITY_FINGERPRINT);
        // Root cuts a refusal to its reason bound, which the cache and
        // grant answers' decoders here accept exactly.
        assert!(include_str!("../../td-authd/src/software.rs")
            .contains("pub(crate) const REASON_BYTES: usize = 200;"));
        assert!(AUTHORITY.contains("const CACHE_REASON_BYTES: usize = 200;"));
        assert_eq!(
            fingerprint(AUTH_CHANNEL),
            AUTH_CHANNEL_FINGERPRINT,
            "shared channel changed: reconcile td-authd/tests/confinement.rs and this pin"
        );
        assert_eq!(
            fingerprint(AUTH_SYS),
            AUTH_SYS_FINGERPRINT,
            "shared sys changed: reconcile td-authd/tests/confinement.rs and this pin"
        );
        assert!(AUTHORITY.starts_with("#![deny(unsafe_code)]"));
        assert_eq!(AUTHORITY.matches("mod channel;").count(), 1);
        assert_eq!(AUTHORITY.matches("mod sys;").count(), 1);
        assert_eq!(AUTHORITY.matches("path =").count(), 10);
        assert_eq!(AUTHORITY.matches("mod consent;").count(), 1);
        // `9a`'s admission rules: std-only, and neither one reaches the
        // channel, a descriptor or a raw call.
        for (name, source, pin) in [
            (
                "primary_account.rs",
                include_str!("../../td-authd/src/primary_account.rs"),
                0x4f03d336c3420d68,
            ),
            (
                "hostname.rs",
                include_str!("../../td-firstboot/src/hostname.rs"),
                0x49026f28c1db76ec,
            ),
        ] {
            assert_eq!(
                fingerprint(source),
                pin,
                "shared {name} changed: reconcile td-authd and this pin"
            );
            for forbidden in ["unsafe", "sys::", "channel", "from_raw_fd", "asm!"] {
                assert!(!source.contains(forbidden), "{name}: {forbidden}");
            }
        }
        assert_eq!(AUTHORITY.matches("mod primary_account;").count(), 1);
        assert_eq!(AUTHORITY.matches("mod hostname;").count(), 1);
        assert_eq!(AUTH_SYS.matches("unsafe").count(), 4);
        assert_eq!(AUTH_SYS.matches("#[allow(unsafe_code)]").count(), 2);
        assert_eq!(AUTH_SYS.matches("const SYS_").count(), 4);
        for (name, source) in OTHER {
            // Negative scan: modules without tests are scanned in full.
            let source = source
                .split_once("\n#[cfg(test)]\nmod tests {")
                .map_or(*source, |(body, _)| body);
            for forbidden in ["io::stdin(", "fd/0", "from_raw_fd(0"] {
                assert!(
                    !source.contains(forbidden),
                    "{name}: inherited authority stdin access"
                );
            }
        }
        // Only the disjoint headless personality receives an ordinary stdin
        // reader. No module may independently acquire the authority endpoint.
        assert_eq!(production(MAIN).matches("std::io::stdin()").count(), 1);
        assert!(production(MAIN).contains(
            "\"headless\" => headless::run(args.get(1..).ok_or_else(usage)?, std::io::stdin()),"
        ));
        let client = production(AUTHORITY);
        for absent in [
            "::Command",
            "pre_exec",
            ".exec(",
            "println!",
            "eprintln!",
            "sys::",
        ] {
            assert!(!client.contains(absent), "{absent}");
        }
        assert_eq!(client.matches(".spawn(").count(), 1);
        assert_eq!(client.matches("Channel::from_stdin(0)").count(), 1);
        assert_eq!(client.matches("std::process::exit(1)").count(), 1);
        let greeting = client.find("Channel::from_stdin(0)").unwrap();
        assert!(greeting < client.find("std::thread::Builder").unwrap());
        let run = MAIN
            .split_once("fn run_compositor(")
            .unwrap()
            .1
            .split_once("fn selftest(")
            .unwrap()
            .0;
        assert!(
            run.find("authority::Launcher::connect()").unwrap()
                < run.find("Framebuffer::open").unwrap()
        );
        assert!(
            run.find("authority::Launcher::connect()").unwrap()
                < run.find("drm::open_kms").unwrap()
        );
        assert!(
            run.find("authority::Launcher::connect()").unwrap() < run.find("input::start").unwrap()
        );
        // The prepared session binds a live boot's setup intake, so the
        // wizard, started once the display probe answers, finds it.
        assert!(
            run.find("authority::Launcher::connect()").unwrap()
                < run.find("server::serve(").unwrap()
        );
    }

    #[test]
    fn confinement_inventory_covers_every_module() {
        let mut declared: Vec<&str> = MAIN
            .lines()
            .chain(include_str!("runtime.rs").lines())
            .filter_map(|line| {
                line.strip_prefix("pub ")
                    .unwrap_or(line)
                    .strip_prefix("mod ")?
                    .strip_suffix(';')
            })
            .collect();
        let mut inventoried: Vec<&str> = OTHER
            .iter()
            .filter_map(|(name, _)| name.strip_suffix(".rs"))
            // sys.rs declares scm and link.rs its test links themselves;
            // main.rs declares sys.
            .filter(|name| !["scm", "link_table"].contains(name))
            .chain(std::iter::once("sys"))
            .collect();
        declared.sort_unstable();
        inventoried.sort_unstable();
        assert_eq!(inventoried, declared);
    }

    #[test]
    fn importer_is_a_safe_standalone_crate_root() {
        for (name, importer) in IMPORTERS {
            assert!(
                importer.starts_with("#![deny(unsafe_code)]"),
                "{name} does not deny unsafe"
            );
            assert_eq!(occurrences(importer, "unsafe"), 1, "{name}");
            assert_eq!(occurrences(importer, "#[allow(unsafe_code)]"), 0, "{name}");
            assert_eq!(occurrences(importer, "core::arch::asm!"), 0, "{name}");
        }
        assert_eq!(occurrences(SHARED_SHA256, "unsafe"), 0);
        assert_eq!(occurrences(SHARED_SHA256, "core::arch::asm!"), 0);
    }

    /// Four scoped `unsafe` bodies plus the mapping's `Send`, and the fourth
    /// body is a different CLASS from the other three.
    ///
    /// `syscall5`, `syscall6` and the descriptor adoption are instruction
    /// one-shots: the unsafe begins at an instruction and ends when it returns,
    /// and what returns is a number that safe code then owns. `bytes_mut` is
    /// not. It lends a slice over kernel-owned memory which outlives the call
    /// and crosses a module boundary, because the renderer writes pixels INTO
    /// the mapping — the lifetime-carrying class UNSAFE.md, td-compositor budgeted before
    /// any of it existed. Pinning each body by its exact text is what stops a
    /// fifth from arriving quietly beside them.
    ///
    /// The fifth ALLOWANCE is not a body. The KMS backend lives in the
    /// runtime, which crosses threads behind its lock, so the region that
    /// owns a mapping must be `Send`; a raw pointer field makes it `!Send`
    /// by default. The impl is pinned whole, and `Sync` is pinned absent:
    /// a shared reference lends nothing, so nothing needs it.
    #[test]
    fn scoped_unsafe_is_the_syscalls_the_adoption_the_mapping_and_its_send() {
        let syscall_body = r#"#[allow(unsafe_code)]
fn syscall5(number: usize, a1: usize, a2: usize, a3: usize, a4: usize, a5: usize) -> isize {
    let result: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    result
}"#;
        assert!(MAIN.contains("#![deny(unsafe_code)]"));
        let adoption_body = r#"    #[allow(unsafe_code)]
    pub fn into_file(self) -> File {
        let owned = ManuallyDrop::new(self);
        // SAFETY: `ReceivedFd::adopt` accepted one live descriptor the kernel
        // installed for this process — by SCM_RIGHTS, as an exported sync
        // file, or as a new memfd — this consumes its sole owner, and
        // `ManuallyDrop` prevents the raw close path from running after
        // `File` assumes that ownership.
        unsafe { File::from_raw_fd(owned.fd) }
    }"#;
        let syscall6_body = r#"#[allow(unsafe_code)]
fn syscall6(
    number: usize,
    a1: usize,
    a2: usize,
    a3: usize,
    a4: usize,
    a5: usize,
    a6: usize,
) -> isize {
    let result: isize;
    unsafe {
        core::arch::asm!(
            "syscall",
            inlateout("rax") number as isize => result,
            in("rdi") a1,
            in("rsi") a2,
            in("rdx") a3,
            in("r10") a4,
            in("r8") a5,
            in("r9") a6,
            lateout("rcx") _,
            lateout("r11") _,
            options(nostack, preserves_flags),
        );
    }
    result
}"#;
        let mapping_body = r#"    #[allow(unsafe_code)]
    pub fn bytes_mut(&mut self) -> &mut [u8] {
        // SAFETY: `map_owned` is the sole constructor and returns only after
        // `mmap` answered a live mapping of exactly `length` bytes at
        // `address`. `Drop` is the only unmap and cannot have run while this
        // `&mut self` exists, and the returned borrow cannot outlive it.
        unsafe { core::slice::from_raw_parts_mut(self.address, self.length) }
    }"#;
        let send_impl = r#"#[allow(unsafe_code)]
unsafe impl Send for MappedRegion {}"#;
        assert_eq!(occurrences(SYS, "#[allow(unsafe_code)]"), 7);
        assert_eq!(occurrences(SYS, "unsafe {"), 5);
        assert_eq!(occurrences(SYS, "unsafe impl"), 2);
        assert_eq!(occurrences(SYS, send_impl), 1);
        assert_eq!(
            occurrences(
                SYS,
                "#[allow(unsafe_code)]\nunsafe impl Sync for SnapshotMapping {}"
            ),
            1
        );
        assert!(!SYS.contains("impl Sync for MappedRegion"));
        assert_eq!(occurrences(SYS, "core::arch::asm!"), 2);
        assert_eq!(occurrences(SYS, syscall_body), 1);
        assert_eq!(occurrences(SYS, syscall6_body), 1);
        assert_eq!(occurrences(SYS, adoption_body), 1);
        assert_eq!(occurrences(SYS, mapping_body), 1);
        assert_eq!(occurrences(SYS, "File::from_raw_fd("), 1);
        // Both borrows use the guard's exact mapping.
        assert_eq!(occurrences(SYS, "core::slice::from_raw_parts("), 1);
        assert!(SYS.contains("pub fn bytes(&self) -> &[u8] {\n        // SAFETY: the guard owns this entire mapping. Only completed\n        // scanout is borrowed, and the borrow prevents resubmission.\n        unsafe { core::slice::from_raw_parts(self.address, self.length) }"));
        assert_eq!(occurrences(SYS, "core::slice::from_raw_parts_mut("), 1);
        for syscall in [
            "const SYS_CLOSE: usize = 3;",
            "const SYS_POLL: usize = 7;",
            "const SYS_MMAP: usize = 9;",
            "const SYS_MUNMAP: usize = 11;",
            "const SYS_IOCTL: usize = 16;",
            "const SYS_SENDMSG: usize = 46;",
            "const SYS_RECVMSG: usize = 47;",
            "const SYS_GETSOCKOPT: usize = 55;",
            "const SYS_FCNTL: usize = 72;",
            "const SYS_FSTATFS: usize = 138;",
            "const SYS_CLOCK_GETTIME: usize = 228;",
            "const SYS_MEMFD_CREATE: usize = 319;",
        ] {
            assert!(SYS.contains(syscall), "{syscall}");
        }
        assert_eq!(occurrences(SYS, "const SYS_"), 12);
        for (name, source) in OTHER {
            if *name == "allocation.rs" {
                assert!(source.starts_with("#![forbid(unsafe_code)]\n"));
            }
            assert_eq!(
                source.matches("unsafe").count(),
                usize::from(matches!(*name, "authority.rs" | "allocation.rs")),
                "{name} changed its permitted denial-only keyword count"
            );
            assert!(
                !source.contains("core::arch::asm!"),
                "{name} introduced another raw syscall body"
            );
        }
    }

    /// Server-created ids must reach the wire in the order they are
    /// allocated, or libwayland-client refuses the one that skipped ahead.
    /// Data offers are allocated and introduced under the client's data
    /// lock on the seat thread; `create`'s buffer is allocated, admitted
    /// and introduced by `created` under one hold of the same lock, so
    /// neither can overtake the other. A scope that let the guard go
    /// before the send, or a second allocation site, reds this.
    #[test]
    fn a_created_buffers_server_id_is_introduced_under_the_data_lock() {
        let server = production(include_str!("server.rs"));
        let body = server
            .split("fn create_server_buffer(")
            .nth(1)
            .and_then(|body| body.split("\n    }\n").next())
            .unwrap();
        let lock = body.find("let mut data = data_objects").unwrap();
        let allocate = body.find("data.next_server_id = id").unwrap();
        let admit = body.find("self.admit(id, object)?;").unwrap();
        let send = body.find(".send(&message)").unwrap();
        let release = body.find("drop(data);").unwrap();
        assert!(lock < allocate && allocate < admit && admit < send && send < release);
        // One Arc clone of the field and one lock of it.
        assert_eq!(occurrences(body, "data_objects"), 3);
        assert_eq!(occurrences(body, "drop(data)"), 1);
        assert!(!body.contains("self.send("));
        // The only two allocations of a server id: a data offer's, inside
        // `send_data_selection`'s hold, and this one.
        assert_eq!(occurrences(server, ".next_server_id = "), 2);
        assert_eq!(occurrences(server, "create_server_buffer("), 2);
    }

    #[test]
    fn received_files_share_the_existing_exact_adoption_surface() {
        assert!(production(SYS).contains(
            r#"pub fn take_received(fd: RawFd) -> Result<File, String> {
    ReceivedFd::adopt(fd).map(ReceivedFd::into_file)
}"#
        ));
        assert_eq!(production(SYS).matches("ReceivedFd::adopt(fd)").count(), 1);
        assert_eq!(production(SYS).matches("ReceivedFd::into_file").count(), 1);
        // The exported sync file and the two memfds (the copy helper's
        // destination and the dmabuf format table, both made by `memfd`)
        // are the other descriptors `ReceivedFd` adopts, through the same
        // `into_file`.
        assert_eq!(production(SYS).matches("ReceivedFd::adopt(").count(), 4);
        assert!(SYS.contains("ReceivedFd::adopt(i32::try_from(raw).ok()?)\n            .ok()?\n            .into_file()"));
        assert_eq!(
            production(SYS)
                .matches("Ok(ReceivedFd::adopt(export.fd)?.into_file())")
                .count(),
            1
        );
        assert_eq!(
            production(SYS)
                .matches("Ok(ReceivedFd::adopt(memfd)?.into_file())")
                .count(),
            1
        );
        for (name, source) in OTHER {
            // server.rs adopts a wl_shm pool's descriptor and a dmabuf
            // plane's (`zwp_linux_buffer_params_v1.add`).
            let expected = match *name {
                "client.rs" | "conn.rs" => 1,
                "server.rs" => 2,
                _ => 0,
            };
            assert_eq!(
                source
                    .split_once("\n#[cfg(test)]\nmod tests {")
                    .map_or(*source, |(body, _)| body)
                    .matches("sys::take_received(")
                    .count(),
                expected,
                "{name} changed the received-file adoption roster"
            );
        }
        let client = production(include_str!("client.rs"));
        assert!(client.contains(
            "let fd = received\n        .fds\n        .pop()\n        .ok_or_else(|| \"demo descriptor transport returned no fd\".to_string())?;\n    let file = sys::take_received(fd)?;"
        ));
    }

    /// Two file-status commands, and `F_ADD_SEALS` with two seal sets: the
    /// copy helper's destination may be neither shrunk nor grown nor sealed
    /// further, and stays writable; the dmabuf format table is sealed
    /// against writing as well, once written. The guard refuses any other
    /// seal argument, so a caller cannot compose a set or leave a seal out,
    /// and each set has its one caller.
    #[test]
    fn the_fcntl_surface_is_two_file_status_commands_and_two_seal_sets() {
        for command in [
            "const F_GETFL: usize = 3;",
            "const F_SETFL: usize = 4;",
            "const O_NONBLOCK: usize = 0o4000;",
            "const F_ADD_SEALS: usize = 1033;",
            "const F_SEAL_SEAL: usize = 0x1;",
            "const F_SEAL_SHRINK: usize = 0x2;",
            "const F_SEAL_GROW: usize = 0x4;",
            "const F_SEAL_WRITE: usize = 0x8;",
            "const SIZE_SEALS: usize = F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_SEAL;",
            "const TABLE_SEALS: usize = SIZE_SEALS | F_SEAL_WRITE;",
        ] {
            assert!(SYS.contains(command), "{command}");
        }
        // The write seal is named only where it is defined and in the
        // table's set.
        assert_eq!(occurrences(production(SYS), "F_SEAL_WRITE"), 2);
        assert!(!SYS.contains("F_GET_SEALS"));
        assert_eq!(occurrences(production(SYS), "F_ADD_SEALS"), 8);
        assert_eq!(occurrences(production(SYS), "TABLE_SEALS"), 3);
        assert_eq!(
            occurrences(
                production(SYS),
                "fcntl(file.as_raw_fd(), F_ADD_SEALS, SIZE_SEALS, \"F_ADD_SEALS\")?;"
            ),
            1
        );
        assert_eq!(
            occurrences(
                production(SYS),
                "fcntl(file.as_raw_fd(), F_ADD_SEALS, TABLE_SEALS, \"F_ADD_SEALS\")?;"
            ),
            1
        );
        // The table is written before it is sealed, by position: no
        // writable mapping exists for the write seal to refuse.
        let table = production(SYS)
            .split("pub fn sealed_table(")
            .nth(1)
            .and_then(|body| body.split("\n}\n").next())
            .unwrap();
        assert!(
            table.find("file.write_all_at(contents, 0)").unwrap()
                < table.find("TABLE_SEALS").unwrap()
        );
        let guard = "    if !matches!(\n        (command, argument),\n        (F_GETFL, _) | (F_SETFL, _) | (F_ADD_SEALS, SIZE_SEALS) | (F_ADD_SEALS, TABLE_SEALS)\n    ) {";
        let entry = r#"    errno_result(
        syscall5(SYS_FCNTL, fd as usize, command, argument, 0, 0),
        operation,
    )"#;
        assert_eq!(occurrences(SYS, guard), 1);
        assert_eq!(occurrences(SYS, entry), 1);
        assert_eq!(occurrences(SYS, "fn fcntl("), 1);
        assert_eq!(
            occurrences(production(SYS), "fcntl(file.as_raw_fd(), F_GETFL, 0"),
            1
        );
        assert_eq!(
            occurrences(
                production(SYS),
                "        F_SETFL,\n        flags | O_NONBLOCK,"
            ),
            1
        );
        assert_eq!(
            occurrences(
                production(SYS),
                "fcntl(file.as_raw_fd(), F_SETFL, flags, \"restore F_SETFL\")?"
            ),
            1
        );
        for wrapper in ["pub fn make_nonblocking(", "pub fn restore_status_flags("] {
            assert_eq!(occurrences(SYS, wrapper), 1, "{wrapper}");
        }
    }

    #[test]
    fn the_peer_credential_surface_is_one_exact_uid_query() {
        for declaration in [
            "const SOL_SOCKET: i32 = 1;",
            "const SO_PEERCRED: i32 = 17;",
            "let mut credentials = [0u32; 3];",
            "if length != expected {",
            ".get(1)\n        .copied()",
        ] {
            assert!(SYS.contains(declaration), "{declaration}");
        }
        assert_eq!(occurrences(SYS, "pub fn peer_uid("), 1);
        assert_eq!(occurrences(production(SYS), "SO_PEERCRED"), 7);
        assert_eq!(occurrences(production(SYS), "SOL_SOCKET as usize"), 2);
        assert_eq!(occurrences(production(SYS), "as *mut [u32; 3]"), 1);
        assert_eq!(occurrences(production(SYS), "as *mut u32"), 2);
    }

    /// The person's account is the installed one, whatever its name: no
    /// source names the stock VM's home. Whole files, since production
    /// modules may follow a test module (vm_wire.rs), and the needle is
    /// built so this test does not name it.
    #[test]
    fn no_source_names_the_stock_account_home() {
        let home = ["/home/", "tester"].concat();
        for (name, source) in [("main.rs", MAIN), ("sys.rs", SYS)]
            .iter()
            .chain(OTHER.iter())
            .chain(IMPORTERS.iter())
        {
            assert!(!source.contains(&home), "{name}");
        }
    }

    #[test]
    fn confinement_inventory_covers_every_source_file() {
        let directory = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut actual = std::fs::read_dir(directory)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("rs"))
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        actual.sort();
        let mut inventoried = vec!["main.rs".to_string(), "sys.rs".to_string()];
        inventoried.extend(
            OTHER
                .iter()
                .filter(|(name, _)| !MOUNTED.contains(name))
                .map(|(name, _)| (*name).to_string()),
        );
        inventoried.sort();
        assert_eq!(inventoried, actual);
    }

    /// `ioctl(2)`'s request number chooses the operation, so the roster is the
    /// confinement: these thirty-five values and one allow-list.
    ///
    /// Four DRM numbers READ a card. `DROP_MASTER` releases authority that
    /// opening a primary node granted without being asked, and `SET_MASTER`
    /// takes it back deliberately, for the KMS backend's life. The dumb trio
    /// allocates, maps and frees. `GETCRTC` reads a CRTC, `ADDFB2` registers
    /// a framebuffer and `RMFB` unregisters one. The atomic three commit a
    /// modeset, a frame, a cursor change or a test of one, and create and
    /// destroy the mode's blob. The plane-discovery six read planes and the
    /// properties of planes, CRTCs and connectors, after `SET_CLIENT_CAP`
    /// asks for atomic; they, the atomic three and `GET_CAP`, which reads the
    /// cursor plane's size, report a `Copy` `DrmFailure` through their own
    /// retry loop, which reaches the same allow-list.
    ///
    /// `MODE_SETPLANE` is absent, and so are the legacy `MODE_SETCRTC`,
    /// `MODE_PAGE_FLIP`, `MODE_CURSOR` and `MODE_CURSOR2`. A request named
    /// absent after it is admitted asserts nothing while still passing, so a
    /// landing that grows the roster hands the role to something it does not
    /// issue.
    #[test]
    fn the_ioctl_surface_is_thirty_five_pinned_requests() {
        // The fence export: its value, its one fixed flag, its operand, and
        // the one call, through `ioctl_checked`; and `poll`'s one call over
        // the caller's slice and its length, each descriptor asked POLLIN.
        for pinned in [
            "const DMA_BUF_IOCTL_EXPORT_SYNC_FILE: usize = 0xc008_6202;",
            "const DMA_BUF_SYNC_READ: u32 = 1;",
            "struct DmaBufExportSyncFile {\n    flags: u32,\n    fd: i32,\n}",
            "        flags: DMA_BUF_SYNC_READ,\n        fd: -1,",
            "struct PollFd {\n    fd: i32,\n    events: i16,\n    revents: i16,\n}",
            "const POLLIN: i16 = 0x1;",
            "            events: POLLIN,\n            revents: 0,",
            "    let raw = syscall5(\n        SYS_POLL,\n        fds.as_mut_ptr() as usize,\n        fds.len(),\n        timeout_ms as isize as usize,\n        0,\n        0,\n    );",
        ] {
            assert_eq!(occurrences(SYS, pinned), 1, "{pinned}");
        }
        assert_eq!(occurrences(SYS, "DMA_BUF_IOCTL_EXPORT_SYNC_FILE,"), 1);
        assert_eq!(occurrences(SYS, "SYS_POLL"), 2);
        for request in [
            "const EVIOCGABS_X: usize = 0x8018_4540;",
            "const EVIOCGABS_Y: usize = 0x8018_4541;",
            "const EVIOCSCLOCKID: usize = 0x4004_45a0;",
            "const DRM_IOCTL_VERSION: usize = 0xc040_6400;",
            "const DRM_IOCTL_MODE_GETRESOURCES: usize = 0xc040_64a0;",
            "const DRM_IOCTL_MODE_GETENCODER: usize = 0xc014_64a6;",
            "const DRM_IOCTL_MODE_GETCONNECTOR: usize = 0xc050_64a7;",
            "const DRM_IOCTL_DROP_MASTER: usize = 0x0000_641f;",
            "const DRM_IOCTL_MODE_CREATE_DUMB: usize = 0xc020_64b2;",
            "const DRM_IOCTL_MODE_MAP_DUMB: usize = 0xc010_64b3;",
            "const DRM_IOCTL_MODE_DESTROY_DUMB: usize = 0xc004_64b4;",
            "const DRM_IOCTL_SET_MASTER: usize = 0x0000_641e;",
            "const DRM_IOCTL_MODE_GETCRTC: usize = 0xc068_64a1;",
            "const DRM_IOCTL_MODE_RMFB: usize = 0xc004_64af;",
            "const DRM_IOCTL_MODE_ADDFB2: usize = 0xc068_64b8;",
            "const DRM_IOCTL_MODE_ATOMIC: usize = 0xc038_64bc;",
            "const DRM_IOCTL_MODE_CREATEPROPBLOB: usize = 0xc010_64bd;",
            "const DRM_IOCTL_MODE_DESTROYPROPBLOB: usize = 0xc004_64be;",
            "const DRM_IOCTL_SET_CLIENT_CAP: usize = 0x4010_640d;",
            "const DRM_IOCTL_MODE_GETPROPERTY: usize = 0xc040_64aa;",
            "const DRM_IOCTL_MODE_GETPROPBLOB: usize = 0xc010_64ac;",
            "const DRM_IOCTL_MODE_GETPLANERESOURCES: usize = 0xc010_64b5;",
            "const DRM_IOCTL_MODE_GETPLANE: usize = 0xc020_64b6;",
            "const DRM_IOCTL_MODE_OBJ_GETPROPERTIES: usize = 0xc020_64b9;",
            "const DRM_IOCTL_GET_CAP: usize = 0xc010_640c;",
            "const DRM_IOCTL_AMDGPU_CTX: usize = 0xc010_6442;",
            "const DRM_IOCTL_AMDGPU_GEM_CREATE: usize = 0xc020_6440;",
            "const DRM_IOCTL_GEM_CLOSE: usize = 0x4008_6409;",
            "const DRM_IOCTL_PRIME_HANDLE_TO_FD: usize = 0xc00c_642d;",
            "let mut prime = [handle, 0x80000 | 2, u32::MAX];",
            "DRM_IOCTL_PRIME_HANDLE_TO_FD,\n        prime.as_mut_ptr() as usize,",
            "const DRM_IOCTL_AMDGPU_INFO: usize = 0x4020_6445;",
            "const DRM_IOCTL_AMDGPU_GEM_MMAP: usize = 0xc008_6441;",
            "const DRM_IOCTL_AMDGPU_GEM_VA: usize = 0x4040_6448;",
            "const DRM_IOCTL_AMDGPU_CS: usize = 0xc018_6444;",
            "const DRM_IOCTL_AMDGPU_WAIT_CS: usize = 0xc020_6449;",
        ] {
            assert!(SYS.contains(request), "{request}");
        }
        // The two client capabilities, by enum, each set to 1 and to nothing
        // else.
        let production_sys = production(SYS);
        for contract in [
            "#[repr(C, align(8))]\nstruct DrmAmdgpuCtx([u32; 4]);",
            "pub enum AmdgpuCtx {\n    Allocate,\n    Query(u32),\n    Query2(u32),\n}",
            "Self::Allocate => first,",
            "Self::Query(_) => status,",
            "Self::Query2(_) => first,",
            "Self::Allocate => [1, 0, 0, 0],",
            "Self::Query(id) => [3, 0, id, 0],",
            "Self::Query2(id) => [4, 0, id, 0],",
            "let mut request = op.request();",
            "DRM_IOCTL_AMDGPU_CTX,\n        std::ptr::from_mut(&mut request) as usize,",
            "let mut request = [bytes, 4096, 2, 1 | 4];",
            "let mut request = [handle, 0u32];",
            "DRM_IOCTL_AMDGPU_GEM_CREATE,\n        request.as_mut_ptr() as usize,",
            "DRM_IOCTL_GEM_CLOSE,\n        request.as_mut_ptr() as usize,",
        ] {
            assert_eq!(occurrences(production_sys, contract), 1, "{contract:?}");
        }
        for contract in [
            "const DRM_CLIENT_CAP_ATOMIC: u64 = 3;",
            "const DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT: u64 = 6;",
            "        ClientCap::Atomic => DRM_CLIENT_CAP_ATOMIC,\n        ClientCap::CursorPlaneHotspot => DRM_CLIENT_CAP_CURSOR_PLANE_HOTSPOT,",
            "        capability,\n        value: 1,\n",
        ] {
            assert_eq!(occurrences(production_sys, contract), 1, "{contract:?}");
        }
        assert_eq!(occurrences(production_sys, "=> DRM_CLIENT_CAP_"), 2);
        // An atomic commit's flags come from its mode's arm and no caller
        // composes them; the kernel reads only the request's own four arrays,
        // each sliced to the length its count states, and a request whose
        // per-object counts do not add up to its properties is refused before
        // it is issued. A mode blob is read from one whole `DrmModeInfo`.
        for contract in [
            "const DRM_MODE_PAGE_FLIP_EVENT: u32 = 0x01;",
            "const DRM_MODE_ATOMIC_TEST_ONLY: u32 = 0x0100;",
            "const DRM_MODE_ATOMIC_NONBLOCK: u32 = 0x0200;",
            "const DRM_MODE_ATOMIC_ALLOW_MODESET: u32 = 0x0400;",
            "        AtomicMode::Test => (DRM_MODE_ATOMIC_TEST_ONLY, 0),\n        AtomicMode::Modeset => (DRM_MODE_ATOMIC_ALLOW_MODESET, 0),\n        AtomicMode::Flip { user_data } => (\n            DRM_MODE_ATOMIC_NONBLOCK | DRM_MODE_PAGE_FLIP_EVENT,\n            user_data,\n        ),",
            "    let objects = request\n        .objects\n        .get_mut(..request.object_len)\n        .ok_or(refused)?;\n    let counts = request\n        .counts\n        .get_mut(..request.object_len)\n        .ok_or(refused)?;\n    let properties = request\n        .properties\n        .get_mut(..request.property_len)\n        .ok_or(refused)?;\n    let values = request\n        .values\n        .get_mut(..request.property_len)\n        .ok_or(refused)?;",
            "    if Some(counted) != u64::try_from(properties.len()).ok() || properties.len() != values.len() {",
            "        count_objs: storage_len(objects.len(), OPERATION)?,\n        objs_ptr: address_of(objects),\n        count_props_ptr: address_of(counts),\n        props_ptr: address_of(properties),\n        prop_values_ptr: address_of(values),\n        reserved: 0,",
            "pub fn drm_create_mode_blob(card: &impl AsRawFd, mode: &DrmModeInfo) -> Result<u32, DrmFailure> {",
            "        data: std::ptr::from_ref(mode) as usize as u64,\n        length: storage_len(std::mem::size_of::<DrmModeInfo>(), OPERATION)?,",
        ] {
            assert_eq!(occurrences(production_sys, contract), 1, "{contract:?}");
        }
        assert_eq!(occurrences(production_sys, "from_ref("), 1);
        // A framebuffer is registered in one of two formats, by enum.
        for contract in [
            "const DRM_FORMAT_XRGB8888: u32 = 0x3432_5258;",
            "const DRM_FORMAT_ARGB8888: u32 = 0x3432_5241;",
            "            FbFormat::Xrgb8888 => DRM_FORMAT_XRGB8888,\n            FbFormat::Argb8888 => DRM_FORMAT_ARGB8888,",
        ] {
            assert_eq!(occurrences(production_sys, contract), 1, "{contract:?}");
        }
        // `GET_CAP` reads the cursor plane's two extents and nothing else,
        // chosen by enum.
        for contract in [
            "const DRM_CAP_CURSOR_WIDTH: u64 = 0x8;",
            "const DRM_CAP_CURSOR_HEIGHT: u64 = 0x9;",
            "        CursorCap::Width => DRM_CAP_CURSOR_WIDTH,\n        CursorCap::Height => DRM_CAP_CURSOR_HEIGHT,",
        ] {
            assert_eq!(occurrences(production_sys, contract), 1, "{contract:?}");
        }
        assert_eq!(occurrences(production_sys, "=> DRM_CAP_CURSOR_"), 2);
        // The terminal's PTY requests left with td-term, which owns them in
        // td-ui's surface; the compositor owns no terminal.
        assert_eq!(occurrences(SYS, "const TIOC"), 0);
        for number in ["0x4004_5431", "0x5441", "0x5414", "0x5413"] {
            assert!(!production(SYS).contains(number), "{number}");
        }
        assert_eq!(occurrences(SYS, "const EVIOCGABS"), 2);
        assert_eq!(occurrences(SYS, "const DRM_IOCTL_"), 31);
        // The legacy modeset, flip and cursor requests and `SETPLANE`, which
        // overlay placement would add, are not DECLARED, and none of their
        // numbers appears at all. The declaration is the thing to forbid
        // rather than the name, which prose may still use.
        //
        // Listed individually rather than by prefix: the claim is that each of
        // these is absent, and a prefix count of zero would also pass if the
        // naming convention changed. Over the SHIPPED half, because `sys.rs`'s
        // own test issues each to prove the allow-list refuses it — a pin
        // that moved whenever a test did would pin nothing.
        for absent in [
            "const DRM_IOCTL_MODE_SETPLANE",
            "const DRM_IOCTL_MODE_SETCRTC",
            "const DRM_IOCTL_MODE_PAGE_FLIP",
            "const DRM_IOCTL_MODE_CURSOR",
            "0xc030_64b7",
            "0xc068_64a2",
            "0xc018_64b0",
            "0xc01c_64a3",
            "0xc024_64bb",
        ] {
            assert!(
                !production(SYS).contains(absent),
                "{absent} is not this increment's"
            );
        }
        // The two evdev requests differ in ONE nibble, and the size field of
        // each has to be the 24 bytes `ABSINFO_WORDS` declares — so the axis
        // is chosen by an enum ARM rather than by a number at a call site.
        // Counted over the shipped half alone, as the roster scans below are:
        // the crate's own tests name these numbers to assert things about
        // them, and a pin that moved whenever a test did would pin nothing.
        // Three each: the declaration, the guard, and the arm that picks it.
        assert_eq!(occurrences(SYS, "const ABSINFO_WORDS: usize = 6;"), 1);
        assert_eq!(occurrences(production(SYS), "EVIOCGABS_X"), 3);
        assert_eq!(occurrences(production(SYS), "EVIOCGABS_Y"), 3);
        // The guard names each request once more; every other mention is a
        // wrapper passing it to the one entry point.
        let guard = r#"    if !matches!(
        request,
        EVIOCGABS_X
            | EVIOCGABS_Y
            | EVIOCSCLOCKID
            | DRM_IOCTL_VERSION
            | DRM_IOCTL_MODE_GETRESOURCES
            | DRM_IOCTL_MODE_GETENCODER
            | DRM_IOCTL_MODE_GETCONNECTOR
            | DRM_IOCTL_DROP_MASTER
            | DRM_IOCTL_MODE_CREATE_DUMB
            | DRM_IOCTL_MODE_MAP_DUMB
            | DRM_IOCTL_MODE_DESTROY_DUMB
            | DRM_IOCTL_SET_MASTER
            | DRM_IOCTL_MODE_GETCRTC
            | DRM_IOCTL_MODE_RMFB
            | DRM_IOCTL_MODE_ADDFB2
            | DRM_IOCTL_MODE_ATOMIC
            | DRM_IOCTL_MODE_CREATEPROPBLOB
            | DRM_IOCTL_MODE_DESTROYPROPBLOB
            | DRM_IOCTL_SET_CLIENT_CAP
            | DRM_IOCTL_MODE_GETPROPERTY
            | DRM_IOCTL_MODE_GETPROPBLOB
            | DRM_IOCTL_MODE_GETPLANERESOURCES
            | DRM_IOCTL_MODE_GETPLANE
            | DRM_IOCTL_MODE_OBJ_GETPROPERTIES
            | DRM_IOCTL_GET_CAP
            | DRM_IOCTL_AMDGPU_CTX
            | DRM_IOCTL_AMDGPU_GEM_CREATE
            | DRM_IOCTL_GEM_CLOSE
            | DRM_IOCTL_PRIME_HANDLE_TO_FD
            | DRM_IOCTL_AMDGPU_INFO
            | DRM_IOCTL_AMDGPU_GEM_MMAP
            | DRM_IOCTL_AMDGPU_GEM_VA
            | DRM_IOCTL_AMDGPU_CS
            | DRM_IOCTL_AMDGPU_WAIT_CS
            | DMA_BUF_IOCTL_EXPORT_SYNC_FILE
    ) {"#;
        assert_eq!(occurrences(SYS, guard), 1);
        let entry = r#"    Ok(syscall5(SYS_IOCTL, fd as usize, request, argument, 0, 0))"#;
        assert_eq!(occurrences(SYS, entry), 1);
        assert_eq!(occurrences(SYS, "fn ioctl("), 1);
        assert_eq!(occurrences(SYS, "fn ioctl_checked("), 1);
        assert_eq!(occurrences(SYS, "fn drm_ioctl("), 1);
        let production_sys = production(SYS);
        let prose = occurrences(production_sys, "ioctl(2)");
        let every = occurrences(production_sys, "ioctl(") - prose;
        let drm = occurrences(production_sys, "drm_ioctl(");
        // One definition plus exactly one call site for the evdev entry
        // point, the axes; the clock goes through `ioctl_checked` itself, to
        // keep its errno. A third wrapper reusing a pinned request would
        // satisfy every other assertion here.
        assert_eq!(
            every - drm - occurrences(production_sys, "compute_ioctl("),
            2
        );
        // One definition plus the fifteen requests the twelve DRM wrappers
        // issue: two each for the three that ask a count before they ask for
        // data, one for the encoder, whose answer is a fixed-size struct, one
        // each to take and give back mastership, one each to create, map and
        // destroy a dumb buffer, one to read a CRTC, and one each to register
        // a framebuffer and unregister it.
        assert_eq!(drm, 16);
        // Both entry points reach the SAME allow-list, and it is defined once.
        // This is the assertion that stops a second `syscall5(SYS_IOCTL, ..)`
        // growing beside the roster instead of behind it.
        // GEM creation and close use the same entry without retry.
        assert_eq!(occurrences(production_sys, "ioctl_checked("), 10);
        assert_eq!(occurrences(production_sys, "compute_ioctl("), 5);
        assert_eq!(occurrences(production_sys, "map_owned("), 3);
        for operand in [
            "if (request >> 16) & 0x3fff != std::mem::size_of_val(&words) {",
            "ioctl_checked(card.as_raw_fd(), request, words.as_mut_ptr() as usize, op)",
            "DRM_IOCTL_AMDGPU_INFO,\n        [info.as_mut_ptr() as u64, (2u64 << 32) | 40, 1, 0]",
            "DRM_IOCTL_AMDGPU_GEM_MMAP,\n        [u64::from(handle)]",
            "map_owned(card.as_raw_fd(), offset as usize, length)",
            "COMPUTE_CODE if bytes == 8192 => (0, 2 | 8),",
            "COMPUTE_INPUT if bytes <= 32 << 20 => (8192, 2),",
            "COMPUTE_FIRST | COMPUTE_SECOND if bytes <= 16 << 20 => (0, 2 | 4),",
            "DRM_IOCTL_AMDGPU_GEM_VA,\n        [\n            u64::from(handle),\n            1 | (flags << 32),\n            base,\n            offset,\n            bytes,\n            0,\n            0,\n            0,",
            "_ if SNAPSHOTS.contains(&base) && bytes <= 16 << 20 => (0, 2),",
            "let mut entries = [u64::from(input), u64::from(output), 0, 0, 0, 0];",
            "let list = [0, (8u64 << 32) | count as u64, entries.as_ptr() as u64];",
            "let ib = [1u64 << 38, COMPUTE_IB, (1u64 << 32) | u64::from(bytes), 0];",
            "let handles = [(6u64 << 32) | 6, list.as_ptr() as u64];",
            "let commands = [(8u64 << 32) | 1, ib.as_ptr() as u64];",
            "let chunks = [handles.as_ptr() as u64, commands.as_ptr() as u64];",
            "DRM_IOCTL_AMDGPU_CS,\n        [u64::from(ctx), 2, chunks.as_ptr() as u64]",
            "DRM_IOCTL_AMDGPU_WAIT_CS,\n        [seq, 0, 1, u64::from(ctx) << 32]",
        ] {
            assert_eq!(occurrences(production_sys, operand), 1, "{operand}");
        }
        // The quiet loop: one definition, plane discovery's seven calls (the
        // blob asks its length first), the atomic three, GET_CAP and
        // AMDGPU_CTX. It issues through `ioctl_checked`, so it shares the one
        // allow-list rather than growing a second.
        assert_eq!(occurrences(production_sys, "fn drm_ioctl_quiet("), 1);
        assert_eq!(occurrences(production_sys, "drm_ioctl_quiet("), 13);
        assert!(SYS.contains(
            "        let Ok(raw) = ioctl_checked(fd, request, argument, operation) else {"
        ));
        assert!(SYS.contains(
            "    let raw = ioctl_checked(\n        device.as_raw_fd(),\n        EVIOCSCLOCKID,\n"
        ));
        assert_eq!(occurrences(production_sys, "syscall5(SYS_IOCTL"), 1);
        // The absolute-axis wrapper takes its request from an AXIS rather than
        // being handed one, so the two evdev numbers are unreachable from any
        // call site.
        assert!(SYS.contains("pub fn absolute_info(device: &impl AsRawFd, axis: AbsAxis)"));
        assert_eq!(
            occurrences(
                SYS,
                "        device.as_raw_fd(),\n        request,\n        (&mut words as *mut [i32; ABSINFO_WORDS]) as usize,\n        name,"
            ),
            1
        );
        // The absinfo's twenty-four bytes are an array whose layout the
        // language guarantees, not an attribute nobody can observe: the three
        // leading words are the same type and a slipped index is a
        // well-formed wrong range.
        assert_eq!(occurrences(SYS, "as *mut [i32; ABSINFO_WORDS]"), 1);
        assert!(SYS.contains("fn absinfo(words: [i32; ABSINFO_WORDS]) -> AbsInfo {"));
        // The DRM wrappers that ask a card about itself, each reaching its
        // own request.
        for (wrapper, request) in [
            ("pub fn drm_driver_name(", "DRM_IOCTL_VERSION"),
            ("pub fn drm_resources(", "DRM_IOCTL_MODE_GETRESOURCES"),
            ("pub fn drm_connector(", "DRM_IOCTL_MODE_GETCONNECTOR"),
            ("pub fn drm_encoder(", "DRM_IOCTL_MODE_GETENCODER"),
            ("pub fn drm_drop_master(", "DRM_IOCTL_DROP_MASTER"),
            ("pub fn drm_set_client_cap(", "DRM_IOCTL_SET_CLIENT_CAP"),
            ("pub fn drm_plane_ids<", "DRM_IOCTL_MODE_GETPLANERESOURCES"),
            ("pub fn drm_plane(", "DRM_IOCTL_MODE_GETPLANE"),
            (
                "pub fn drm_object_properties(",
                "DRM_IOCTL_MODE_OBJ_GETPROPERTIES",
            ),
            ("pub fn drm_property(", "DRM_IOCTL_MODE_GETPROPERTY"),
            ("pub fn drm_property_blob<", "DRM_IOCTL_MODE_GETPROPBLOB"),
            ("pub fn drm_atomic_commit(", "DRM_IOCTL_MODE_ATOMIC"),
            (
                "pub fn drm_create_mode_blob(",
                "DRM_IOCTL_MODE_CREATEPROPBLOB",
            ),
            ("pub fn drm_destroy_blob(", "DRM_IOCTL_MODE_DESTROYPROPBLOB"),
        ] {
            assert!(SYS.contains(wrapper), "{wrapper}");
            // The declaration, the guard arm, and the call that issues it.
            // Counted over the shipped half, as the rosters above are.
            assert!(
                occurrences(production(SYS), request) >= 3,
                "{request} is not reached from {wrapper}"
            );
        }
        // The cursor plane's size wrapper, issuing its own request once, and
        // each atomic wrapper its own.
        for (wrapper, issued) in [
            ("pub fn drm_cursor_cap(", "        DRM_IOCTL_GET_CAP,\n"),
            ("pub fn drm_amdgpu_ctx(", "        DRM_IOCTL_AMDGPU_CTX,\n"),
            (
                "pub fn drm_atomic_commit(",
                "        DRM_IOCTL_MODE_ATOMIC,\n",
            ),
            (
                "pub fn drm_create_mode_blob(",
                "        DRM_IOCTL_MODE_CREATEPROPBLOB,\n",
            ),
            (
                "pub fn drm_destroy_blob(",
                "        DRM_IOCTL_MODE_DESTROYPROPBLOB,\n",
            ),
        ] {
            let body = production(SYS)
                .split_once(wrapper)
                .and_then(|(_, rest)| rest.split_once("\n}\n"))
                .map(|(body, _)| body)
                .unwrap_or_else(|| panic!("sys.rs no longer defines {wrapper}"));
            assert_eq!(
                occurrences(body, issued),
                1,
                "{wrapper} no longer issues {issued:?}"
            );
            assert_eq!(occurrences(body, "drm_ioctl_quiet("), 1, "{wrapper}");
        }
        // Plane discovery's operand contracts. Each count the kernel reads is
        // derived from the same slice whose address it writes through, so a
        // count can never exceed the storage; the property read never offers
        // enum storage, whose 40-byte records the kernel would otherwise write
        // through a null pointer; and an object's type comes from the arm
        // naming it, so an id is never read as another kind of object.
        let production_sys = production(SYS);
        for operand in [
            "        plane_id_ptr: address_of(ids),\n        count_planes: storage_len(ids.len(), OPERATION)?,",
            "        count_format_types: storage_len(formats.len(), OPERATION)?,\n        format_type_ptr: address_of(formats),",
            "    let capacity = ids.len().min(values.len());",
            "        props_ptr: address_of(ids),\n        prop_values_ptr: address_of(values),\n        count_props: storage_len(capacity, OPERATION)?,",
            "        DrmObject::Crtc(id) => (id, DRM_MODE_OBJECT_CRTC),\n        DrmObject::Connector(id) => (id, DRM_MODE_OBJECT_CONNECTOR),\n        DrmObject::Plane(id) => (id, DRM_MODE_OBJECT_PLANE),",
            "        obj_id,\n        obj_type,\n",
            "const DRM_MODE_OBJECT_CRTC: u32 = 0xcccc_cccc;",
            "const DRM_MODE_OBJECT_CONNECTOR: u32 = 0xc0c0_c0c0;",
            "const DRM_MODE_OBJECT_PLANE: u32 = 0xeeee_eeee;",
            "        values_ptr: address_of(values),\n        enum_blob_ptr: 0,",
            "        count_values: storage_len(values.len(), OPERATION)?,\n        count_enum_blobs: 0,",
            "    let target = data.get_mut(..length).ok_or(DrmFailure::Refused {",
            "        length: probe.length,\n        data: address_of(target),",
        ] {
            assert_eq!(
                occurrences(production_sys, operand),
                1,
                "plane discovery no longer spells {operand:?}"
            );
        }
        // The field's declaration and the one zero: no other value is ever
        // offered.
        assert_eq!(occurrences(production_sys, "enum_blob_ptr: "), 2);
        assert_eq!(occurrences(production_sys, "count_enum_blobs: "), 2);
        // Mastership is RELEASED on the way in, on the one path that opens a
        // card, so the one place it is TAKEN is `open_kms`'s explicit
        // `SET_MASTER`, two syscalls later. An earlier revision asserted the ABSENCE of `DROP_MASTER` as proof of
        // not being master; that had it backwards -- `drm_master_open` grants
        // mastership on the open itself, so the absence pinned that the code
        // could not give back what it had already taken.
        assert!(production(DRM).contains("sys::drm_drop_master(&card)"));
        // The COUNTING call must not be the kernel's force-probe request.
        // `count_modes == 0` re-reads EDID and, in the UAPI header's own words,
        // "can be slow, might cause flickering and the ioctl will block"; the
        // documented counting form is one mode with room for one mode.
        assert!(production(SYS).contains("probe.count_modes = 1;"));
        assert!(production(SYS).contains("probe.modes_ptr = address_of(&mut one_mode);"));
        assert_eq!(occurrences(production(DRM), "OpenOptions::new()"), 1);
        // And the policy module DECLARES no request of its own: the ABI lives
        // in `sys.rs`, so the only requests `drm.rs` can cause are the
        // thirty DRM requests the allow-list admits, reached through the
        // calls pinned above. It may still NAME one in prose, so the claim is
        // about a declaration.
        assert!(!production(DRM).contains("const DRM_IOCTL"));
        // No raw syscall of its own: named as the two forms that would be one,
        // rather than as the word, which this module's own prose uses to say
        // how briefly it holds mastership.
        assert!(!production(DRM).contains("syscall5("));
        assert!(!production(DRM).contains("syscall6("));
        assert!(!production(DRM).contains("asm!"));
        // Nor does the policy module map anything itself. `ScanoutBuffer` OWNS
        // a `MappedRegion` and lends its bytes on, which is the whole point of
        // the region type: the mapping pair is created and destroyed in one
        // module, and `drm.rs` never names either half.
        assert!(!production(DRM).contains("from_raw_parts"));
        assert!(!production(DRM).contains("SYS_MMAP"));
        assert!(!production(DRM).contains("SYS_MUNMAP"));
    }

    /// The backend unwinds in the one order that works, and that order is
    /// field declaration order.
    ///
    /// The restore is an atomic commit, which is the ONE teardown step that
    /// carries `DRM_MASTER` in the kernel's ioctl table -- `GETCRTC`,
    /// `ADDFB2`, `RMFB` and `DESTROYPROPBLOB` carry no flag
    /// (`drm_ioctl.c:686`, `703`, `704`, `716` against `714`). So mastership
    /// has to outlive the restore, and is released after it.
    ///
    /// `RMFB` on a framebuffer still being scanned out is not refused:
    /// `drm_framebuffer_remove` disables the CRTCs using it, because "drm ABI
    /// mandates that we remove any deleted framebuffers from active usage".
    /// Unregistering first therefore blanks the CRTC and leaves the restore
    /// to light it again, which is a flicker and not a failure. The CRTC is
    /// declared before the buffers so that does not happen.
    #[test]
    fn the_backend_unwinds_crtc_then_mastership_then_buffers() {
        let drm = production(DRM);
        // Each release is issued from exactly one place: `Registration` for
        // the owned buffers. Mastership is TAKEN once, by `open_kms`, which
        // keeps it for the backend's life.
        assert_eq!(occurrences(drm, "sys::drm_rm_fb("), 1);
        assert_eq!(occurrences(drm, "sys::drm_set_master("), 1);
        // The chain declares its CRTC before its buffers, so the restore runs
        // before any framebuffer it may be scanning out is unregistered; and
        // the CRTC's own drop restores before it gives mastership back.
        let chain = drm
            .find("pub struct SwapChain<C, M> {")
            .and_then(|start| drm.get(start..))
            .expect("drm.rs no longer declares SwapChain");
        let chain = chain
            .get(..chain.find("\n}").unwrap_or(chain.len()))
            .unwrap_or_default();
        let crtc_field = chain
            .find("    crtc: C,")
            .expect("SwapChain lost its CRTC field");
        let buffers_field = chain
            .find("    buffers: [Slot<M>; 2],")
            .expect("SwapChain lost its buffers field");
        assert!(
            crtc_field < buffers_field,
            "SwapChain declares its buffers before its CRTC, so the framebuffers are \
             unregistered while the CRTC still scans one out"
        );
        // The cursor images likewise, after the CRTC whose drop clears the
        // plane that may show one.
        let cursor_field = chain
            .find("    cursor: Option<CursorImages<M>>,")
            .expect("SwapChain lost its cursor field");
        assert!(
            crtc_field < cursor_field,
            "SwapChain declares its cursor images before its CRTC, so they are freed \
             while the cursor plane may show one"
        );
        assert!(!drm.contains("Drop for SwapChain"));
        let teardown = drm
            .find("impl Drop for CardCrtc {")
            .and_then(|start| drm.get(start..))
            .expect("CardCrtc no longer releases in a Drop");
        let teardown = teardown
            .get(..teardown.find("\n}").unwrap_or(teardown.len()))
            .unwrap_or_default();
        let restore_call = teardown
            .find(
                "sys::drm_atomic_commit(&*self.card, &mut self.restore, sys::AtomicMode::Modeset)",
            )
            .expect("CardCrtc no longer restores its saved state");
        let master_call = teardown
            .find("sys::drm_drop_master(&*self.card)")
            .expect("CardCrtc no longer gives mastership back");
        assert!(
            restore_call < master_call,
            "CardCrtc gives mastership back before the restore that needs it"
        );
        // The restore clears the cursor plane in the same commit, and it is
        // built only once the cursor plane has joined the controls.
        let restore_fn = drm
            .split_once("    fn restore(\n")
            .and_then(|(_, rest)| rest.split_once("\n    }\n"))
            .map(|(body, _)| body)
            .expect("KmsControls no longer builds a restore");
        assert_eq!(
            occurrences(restore_fn, "self.cursor(request, CursorState::Hidden)"),
            1
        );
        assert_eq!(occurrences(restore_fn, "self.dark(request)?;"), 1);
        let dark_fn = drm
            .split_once("    fn dark(")
            .and_then(|(_, rest)| rest.split_once("\n    }\n"))
            .map(|(body, _)| body)
            .expect("KmsControls no longer turns the CRTC off");
        assert!(dark_fn.contains("self.cursor(request, CursorState::Hidden)"));
        let joined = drm
            .find("controls.cursor = Some(control);")
            .expect("open_kms no longer drives the cursor plane it found");
        let built = drm
            .find("        .restore(\n            &mut restore,")
            .expect("open_kms no longer builds the restore");
        assert!(
            joined < built,
            "the restore is built before the cursor plane joins the controls, so it \
             leaves an image on the plane"
        );
        // The restore commit is built at open from the state read then, and
        // its blob outlives the restore: `CardCrtc`'s own `Drop` runs before
        // its fields drop, and only `ModeBlob`'s destroys a blob.
        assert!(drm.contains(
            "        .restore(\n            &mut restore,\n            &saved,\n            saved_blob.as_ref().map(|blob| blob.id),\n        )"
        ));
        assert_eq!(occurrences(drm, "sys::drm_destroy_blob("), 1);
        assert!(drm.contains(
            "impl Drop for ModeBlob {\n    fn drop(&mut self) {\n        let _ = sys::drm_destroy_blob(&*self.card, self.id);"
        ));
        // The restore's connector set is READ rather than substituted. Pinned
        // as the CALL, not merely as the function's existence: reverting this
        // one line to the selected connector leaves `connectors_on_crtc`
        // defined, leaves every sys call site spelled, and silently restores
        // the bug two reviewers caught -- a second lit sink left dark.
        assert!(
            drm.contains("let routed = connectors_on_crtc(&card, scanout.crtc_id)?;"),
            "open_kms no longer reads the CRTC's real connector routing, so its \
             restore is guessing again"
        );
    }

    /// A scanout buffer is unmapped BEFORE its handle is released, and that
    /// ordering is the compiler's rather than a comment's.
    ///
    /// Rust drops struct fields in declaration order, so `region` before
    /// `registration` means munmap before `RMFB` and `DESTROY_DUMB`. An
    /// `impl Drop for ScanoutBuffer` would invert it: a type's own `drop` runs
    /// BEFORE its fields are dropped. Both halves are pinned because either
    /// one alone permits the other order.
    ///
    /// What is pinned is a PREFERENCE, not a safety property. The kernel
    /// tolerates either order, since a GEM mapping holds its own reference to
    /// the object; UNSAFE.md, td-compositor carries the citation and the correction of an
    /// earlier claim that it was required.
    #[test]
    fn a_scanout_buffer_unmaps_before_it_releases_the_handle() {
        let drm = production(DRM);
        assert!(drm.contains("impl Drop for Registration"));
        assert_eq!(occurrences(drm, "sys::drm_destroy_dumb("), 1);
        assert!(
            !drm.contains("impl Drop for ScanoutBuffer"),
            "ScanoutBuffer grew a destructor, which runs before its fields drop"
        );
        let owned = drm
            .find("pub struct ScanoutBuffer {")
            .and_then(|start| drm.get(start..))
            .expect("drm.rs no longer declares ScanoutBuffer");
        let owned = owned
            .get(..owned.find('}').unwrap_or(owned.len()))
            .unwrap_or_default();
        let owned_region = owned
            .find("region: sys::MappedRegion,")
            .expect("ScanoutBuffer no longer holds its mapping by that name");
        let owned_registration = owned
            .find("registration: Registration,")
            .expect("ScanoutBuffer no longer holds its registration by that name");
        assert!(
            owned_region < owned_registration,
            "ScanoutBuffer declares its registration before its mapping"
        );
        let released = drm
            .find("impl Drop for Registration {")
            .and_then(|start| drm.get(start..))
            .expect("Registration no longer releases in a Drop");
        let released = released
            .get(..released.find("\n}").unwrap_or(released.len()))
            .unwrap_or_default();
        let unregister = released
            .find("sys::drm_rm_fb(&*self.card, self.fb_id)")
            .expect("Registration no longer unregisters its framebuffer");
        let destroy = released
            .find("sys::drm_destroy_dumb(&*self.card, self.handle)")
            .expect("Registration no longer frees its handle");
        let close = released
            .find("sys::drm_gem_close(&*self.card, self.handle)")
            .expect("Registration no longer closes its compute handle");
        assert!(
            unregister < destroy && unregister < close,
            "Registration frees the handle before unregistering the framebuffer on it"
        );
    }

    #[test]
    fn syscall_wrapper_is_called_only_by_the_eight_reviewed_operations() {
        let close = r#"errno_result(syscall5(SYS_CLOSE, fd as usize, 0, 0, 0, 0), "close")?"#;
        // The two descriptor syscalls are one-line wrappers carrying this
        // crate's flags; td-secret's scm.rs, mounted beneath, owns the headers,
        // the ancillary parser and the loops, and reaches the kernel only
        // through them.
        let receive = r#"fn recvmsg(stream: &UnixStream, message: &mut scm::MsgHdr) -> isize {
    syscall5(
        SYS_RECVMSG,
        stream.as_raw_fd() as usize,
        (message as *mut scm::MsgHdr) as usize,
        MSG_CMSG_CLOEXEC as usize,
        0,
        0,
    )
}"#;
        let send = r#"fn sendmsg(stream: &UnixStream, message: &scm::MsgHdr) -> isize {
    syscall5(
        SYS_SENDMSG,
        stream.as_raw_fd() as usize,
        (message as *const scm::MsgHdr) as usize,
        0,
        0,
        0,
    )
}"#;
        let peer = r#"syscall5(
            SYS_GETSOCKOPT,
            stream.as_raw_fd() as usize,
            SOL_SOCKET as usize,
            SO_PEERCRED as usize,
            (&mut credentials as *mut [u32; 3]) as usize,
            (&mut length as *mut u32) as usize,
        )"#;
        assert!(SYS.contains("const SO_PEERPIDFD: i32 = 77;"));
        assert!(SYS.contains(
            r#"syscall5(
            SYS_GETSOCKOPT,
            stream.as_raw_fd() as usize,
            SOL_SOCKET as usize,
            SO_PEERPIDFD as usize,
            (&mut fd as *mut i32) as usize,
            (&mut length as *mut u32) as usize,
        )"#
        ));
        let unmap =
            r#"        let _ = syscall5(SYS_MUNMAP, self.address as usize, self.length, 0, 0, 0);"#;
        let map = r#"            SYS_MMAP,
            0,
            length,
            PROT_READ | PROT_WRITE,
            MAP_SHARED,
            fd as usize,
            offset,"#;
        assert_eq!(occurrences(SYS, "syscall5("), 13);
        // The copy helper's destination and the dmabuf format table: one
        // memfd call, closing on exec and admitting seals, with no
        // caller-supplied flag, named by one of two fixed names, each
        // passed by its one caller.
        assert_eq!(occurrences(SYS, "SYS_MEMFD_CREATE"), 2);
        assert_eq!(
            occurrences(
                SYS,
                "    let raw = syscall5(\n        SYS_MEMFD_CREATE,\n        name.as_ptr() as usize,\n        MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL,\n        0,\n        0,\n        0,\n    );"
            ),
            1
        );
        assert_eq!(occurrences(production(SYS), " memfd("), 3);
        assert_eq!(
            occurrences(production(SYS), "fn memfd(name: &'static [u8])"),
            1
        );
        assert_eq!(occurrences(production(SYS), "memfd(MEMFD_NAME)?"), 1);
        assert_eq!(occurrences(production(SYS), "memfd(TABLE_MEMFD_NAME)?"), 1);
        for pinned in [
            "const MFD_CLOEXEC: usize = 0x1;",
            "const MFD_ALLOW_SEALING: usize = 0x2;",
            "const MFD_NOEXEC_SEAL: usize = 0x8;",
            "const MEMFD_NAME: &[u8] = b\"td-dmabuf-copy\\0\";",
            "const TABLE_MEMFD_NAME: &[u8] = b\"td-dmabuf-formats\\0\";",
        ] {
            assert_eq!(occurrences(SYS, pinned), 1, "{pinned}");
        }
        // One `fstatfs` call into fifteen initialized words, whose two
        // readers are the status bar's free space and the dmabuf import's
        // filesystem type.
        assert_eq!(occurrences(SYS, "SYS_FSTATFS"), 2);
        assert!(SYS.contains("let mut words = [0_u64; 15];\n    let result = syscall5(\n        SYS_FSTATFS,\n        file.as_raw_fd() as usize,\n        words.as_mut_ptr() as usize,\n        0,\n        0,\n        0,\n    );\n    (result == 0).then_some(words)"));
        assert_eq!(occurrences(production(SYS), "fstatfs("), 3);
        assert_eq!(occurrences(production(SYS), "fstatfs(directory)?"), 1);
        assert_eq!(
            occurrences(
                production(SYS),
                "fstatfs(file).is_some_and(|[kind, ..]| kind == DMA_BUF_MAGIC)"
            ),
            1
        );
        assert_eq!(
            occurrences(production(SYS), "const DMA_BUF_MAGIC: u64 = 0x444d_4142;"),
            1
        );
        // The definition and the ONE call. `mmap` is the only six-argument
        // syscall this crate makes, and a second caller of `syscall6` would be
        // a second mapping with no region type owning its unmap.
        assert_eq!(occurrences(SYS, "syscall6("), 2);
        assert_eq!(occurrences(SYS, "SYS_MMAP"), 2);
        assert_eq!(occurrences(SYS, "SYS_MUNMAP"), 2);
        assert_eq!(occurrences(SYS, unmap), 1);
        assert_eq!(occurrences(SYS, map), 1);
        // The mapping is pinned to a SHARED read/write mapping of one owned
        // card descriptor, which UNSAFE.md, td-compositor pins: a
        // caller-supplied protection or visibility would make this a general
        // mapping facility rather than the one scanout target it is.
        assert_eq!(occurrences(SYS, "const PROT_READ: usize = 0x1;"), 1);
        assert_eq!(occurrences(SYS, "const PROT_WRITE: usize = 0x2;"), 1);
        assert_eq!(occurrences(SYS, "const MAP_SHARED: usize = 0x1;"), 1);
        // The region is CONSTRUCTED once, and the length it stores is the
        // length `mmap` was called with. UNSAFE.md, td-compositor claims this is pinned;
        // a review found that it was not, and that `length: length + 4096`
        // passed the whole suite while handing out a slice 4096 bytes past the
        // mapping. Pinning the literal is what makes the section's claim true:
        // the two `length`s can no longer drift apart silently.
        let construction = r#"    let region = MappedRegion {
        address: address as *mut u8,
        length,
    };"#;
        assert_eq!(occurrences(SYS, construction), 1);
        // `= MappedRegion {` is the CONSTRUCTION, and there is one. The bare
        // name also spells the declaration and two `impl` headers, so counting
        // that would pin the wrong thing.
        assert_eq!(occurrences(production(SYS), "= MappedRegion {"), 1);
        // And it is not clonable. `Copy` the compiler already refuses for a
        // type with `Drop`; `Clone` it would ACCEPT, because `*mut u8` is
        // `Copy`, and a derive would give two owners one mapping and two
        // unmaps. Pinned as the doc line immediately preceding the
        // declaration, so an attribute cannot be inserted between them.
        let declaration = r#"///   and the borrow cannot outlive the guard.
pub struct MappedRegion {
    address: *mut u8,
    length: usize,
}"#;
        assert_eq!(occurrences(SYS, declaration), 1);
        assert_eq!(occurrences(SYS, "SYS_CLOSE"), 2);
        assert_eq!(occurrences(SYS, "SYS_FCNTL"), 2);
        assert_eq!(occurrences(SYS, "SYS_IOCTL"), 2);
        assert_eq!(occurrences(SYS, "SYS_SENDMSG"), 2);
        assert_eq!(occurrences(SYS, "SYS_RECVMSG"), 2);
        assert_eq!(occurrences(SYS, "SYS_GETSOCKOPT"), 3);
        assert_eq!(occurrences(SYS, close), 1);
        assert_eq!(occurrences(SYS, receive), 1);
        assert_eq!(occurrences(SYS, send), 1);
        assert_eq!(occurrences(SYS, peer), 1);
        for operation in ["fn close_raw(", "fn fcntl(", "pub fn peer_uid("] {
            assert!(SYS.contains(operation), "{operation}");
        }
        for operation in [
            "pub fn recv_with_fds(",
            "pub fn recv_with_fds_into",
            "pub fn send_with_fd(",
            "pub fn send_prefix_with_fd(",
        ] {
            assert!(SCM.contains(operation), "{operation}");
        }
        // scm.rs reaches its parent only through these five names: a child
        // module sees every private item above it, so the import line is the
        // boundary, and a raw name, a syscall or an adoption is refused.
        let scm_production = production(SCM);
        assert_eq!(
            scm_production
                .matches("use super::{close_raw, raw_errno, recvmsg, sendmsg, CONTROL_CAPACITY};")
                .count(),
            1
        );
        assert_eq!(scm_production.matches("super::").count(), 1);
        assert!(!scm_production.contains("crate::"));
        assert_eq!(scm_production.matches("recvmsg(").count(), 1);
        assert_eq!(scm_production.matches("sendmsg(").count(), 1);
        for raw in [
            "asm!",
            "syscall",
            "SYS_",
            "from_raw_fd",
            "take_received",
            "ReceivedFd",
            "adopt(",
            "MSG_CMSG_CLOEXEC",
            "MSG_NOSIGNAL",
        ] {
            assert!(!scm_production.contains(raw), "scm.rs names {raw}");
        }
    }

    #[test]
    fn attention_clocks_pin_the_same_clock_and_native_operand_widths() {
        let source = production(SYS);
        for fragment in [
            "const CLOCK_MONOTONIC: i32 = 1;",
            "let clock: i32 = CLOCK_MONOTONIC;",
            "(&clock as *const i32) as usize",
            "let mut words = [0_i64; 2];",
            "(&mut words as *mut [i64; 2]) as usize",
            "let [seconds, nanos] = words;",
        ] {
            assert!(source.contains(fragment), "{fragment}");
        }
        assert_eq!(occurrences(source, "SYS_CLOCK_GETTIME"), 2);
        assert_eq!(occurrences(source, "EVIOCSCLOCKID"), 4);
        let call = "SYS_CLOCK_GETTIME,\n            CLOCK_MONOTONIC as usize,\n            (&mut words as *mut [i64; 2]) as usize,\n            0,\n            0,\n            0,";
        assert!(source.contains(call));
        for (name, module) in OTHER {
            // The transition test also samples the clock after its write.
            let module = if *name == "runtime.rs" {
                production(module)
            } else {
                module
            };
            assert_eq!(
                occurrences(module, "sys::monotonic_time"),
                2 * usize::from(*name == "runtime.rs"),
                "{name}"
            );
            assert_eq!(
                occurrences(module, "sys::input_monotonic_clock"),
                usize::from(*name == "input.rs"),
                "{name}"
            );
        }
        let first = crate::sys::monotonic_time().unwrap();
        assert!(crate::sys::monotonic_time().unwrap() >= first);
        assert!(
            crate::sys::input_monotonic_clock(&std::fs::File::open("/dev/null").unwrap()).is_err()
        );
    }

    /// Pin each syscall family to its reviewed callers: transport endpoints,
    /// evdev, peer admission, DRM, and the shared clock.
    /// Aliases must not hide an additional caller from these scans.
    #[test]
    fn each_confined_operation_is_reachable_only_from_its_own_module() {
        const TRANSPORT: &[&str] = &[
            "sys::send_with_fd(",
            "sys::send_prefix_with_fd(",
            "sys::recv_with_fds(",
            "sys::take_received(",
            "sys::discard_received(",
            "sys::ReceivedFd::adopt(",
            "sys::ReceivedFd::into_file(",
        ];
        assert!(production(MAIN).contains("runtime.enable_attention(options.terminal_authority)"));
        assert_eq!(
            occurrences(
                production(include_str!("runtime.rs")),
                "crate::sys::monotonic_time()"
            ),
            2
        );
        // One caller, which startup and the hotplug poll share: fatal at
        // startup, and for a late node only after the open and the sysfs
        // reads it proves (td-compositor/DESIGN.md, "Input hotplug").
        let input = production(include_str!("input.rs"));
        assert_eq!(occurrences(input, "sys::input_monotonic_clock(file)"), 1);
        assert!(input.contains(
            "fn select_monotonic(file: &File) -> std::io::Result<()> {\n    \
             sys::input_monotonic_clock(file)\n}"
        ));
        assert_eq!(occurrences(input, "select_monotonic("), 2);
        assert!(input.contains(
            "        if attention_enabled {\n            \
             select_monotonic(&file).map_err(|error| format!(\"EVIOCSCLOCKID: {error}\"))?;\n        }"
        ));
        assert!(input.contains("        let mut clock = select_monotonic;\n"));
        assert_eq!(occurrences(input, "(io.clock)(&file)"), 1);
        assert!(input.contains("        if paired {\n            match (io.clock)(&file) {\n"));
        // The clock proves the reads before it, so it comes after each.
        let admit = input
            .split_once("    /// Steps 1 to 4 for one candidate.\n")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        let clock = admit.find("(io.clock)(&file)").unwrap();
        for read in [
            "lid_switch(&self.sysfs, path)",
            "probe_complete(&self.sysfs, path)",
            "absolute_kind(&self.sysfs, path)",
            "security_key_keyboard(&self.sysfs, path)",
            "describe(&self.sysfs, path, excluded)",
        ] {
            assert!(admit.rfind(read).unwrap() < clock, "{read}");
        }
        assert_eq!(
            occurrences(production(include_str!("runtime.rs")), "sys::"),
            2
        );
        const PEER_AUTH: &[&str] = &["sys::peer_uid("];
        assert!(production(MAIN)
            .contains("session::SocketPolicy::for_authority(options.terminal_authority)"));
        let session = production(include_str!("session.rs"));
        assert_eq!(occurrences(session, "sys::"), 1);
        assert_eq!(occurrences(session, "sys::peer_uid(stream)?"), 1);
        // An absolute pointer's range is asked for where the device file is
        // opened, and again only at a recovery.
        const ABSOLUTE: &[&str] = &["sys::absolute_info("];
        // Each axis asked once and asked FOR ITS OWN COORDINATE, neither of
        // which a runtime test on this gate can see: a pair that asks X twice,
        // or that crosses the two, is a well-formed pair of ranges that maps
        // every report to the wrong part of the screen, and the gate has no
        // absolute device to notice with. The counts alone catch only the
        // first — crossing the two leaves both at one — so the call sites are
        // pinned whole, as `sys.rs`'s wrappers are.
        let input = production(include_str!("input.rs"));
        assert_eq!(occurrences(input, "sys::AbsAxis::X"), 1);
        assert_eq!(occurrences(input, "sys::AbsAxis::Y"), 1);
        for call in [
            "let x = sys::absolute_info(device, sys::AbsAxis::X).ok()?;",
            "let y = sys::absolute_info(device, sys::AbsAxis::Y).ok()?;",
        ] {
            assert!(input.contains(call), "input.rs no longer spells `{call}`");
        }
        // The card is asked four questions and no others, each through the
        // wrapper that owns its request. Pinned as call sites and not merely as
        // a count, for `absolute_info`'s reason one module over: `drm_connector`
        // and `drm_encoder` both take a bare `u32` id, so handing a connector's
        // id to the encoder wrapper type-checks and asks the kernel about
        // whichever object happens to hold that number.
        let drm = production(DRM);
        for call in [
            "if driver != \"amdgpu\" {\n        return Ok(None);\n    }\n    let id = issue(sys::AmdgpuCtx::Allocate)?;",
            "let driver = sys::drm_driver_name(card)?;",
            "let resources =\n        sys::drm_resources(card).map_err(|error| format!(\"{error} (driver {driver})\"))?;",
            "let Ok(connector) = sys::drm_connector(card, *connector_id) else {",
            "if let Ok(encoder) = sys::drm_encoder(card, connector.encoder_id) {",
            "let Ok(encoder) = sys::drm_encoder(card, *encoder_id) else {",
            "sys::drm_drop_master(&card)",
            "let listed = sys::drm_resources(card)?;",
            "let Ok(connector) = sys::drm_connector(card, *id) else {",
            "let Ok(encoder) = sys::drm_encoder(card, connector.encoder_id) else {",
            // The backend's: mastership and the atomic capability, the
            // saved CRTC, the buffers, the mode blob, the commits and the
            // read-back, and the releases.
            "sys::drm_set_master(&card).map_err(|error| {",
            "sys::drm_set_client_cap(&card, sys::ClientCap::Atomic)",
            "let _ = sys::drm_set_client_cap(&card, sys::ClientCap::CursorPlaneHotspot);",
            "let saved = sys::drm_get_crtc(&card, scanout.crtc_id)?;",
            "let buffer = sys::drm_create_dumb(&**card, width, height)?;",
            "let region = sys::drm_map_dumb(&**card, &buffer)?;",
            "self.fb_id = sys::drm_add_fb(&*self.card, format, (width, height), pitch, self.handle)?;",
            "registration.register(format, width, height, pitch)?;",
            "registration.register(sys::FbFormat::Xrgb8888, width, height, pitch)?;",
            "sys::drm_amdgpu_output(&*self.card, bytes)",
            "Release::Gem => sys::drm_gem_close(&*self.card, self.handle),",
            "self.crtc.reset_context.map(|_| Diagnostic {",
            "card: Arc::clone(&self.crtc.card),",
            "width: self.crtc.mode.hdisplay,",
            "height: self.crtc.mode.vdisplay,",
            "stride: self.stride,",
            "plane: self.crtc.controls.primary.id,",
            "property: self.crtc.controls.primary.fb_id,",
            "let _ = sys::drm_rm_fb(&*self.card, self.fb_id);",
            "let _ = sys::drm_destroy_dumb(&*self.card, self.handle);",
            "id: sys::drm_create_mode_blob(&**card, mode)?,",
            "let _ = sys::drm_destroy_blob(&*self.card, self.id);",
            "self.commit(request, sys::AtomicMode::Flip { user_data: cookie })",
            "self.commit(request, sys::AtomicMode::Test)",
            "sys::drm_atomic_commit(&*self.card, &mut request, mode)",
            "sys::drm_atomic_commit(&*self.card, &mut request, sys::AtomicMode::Test)",
            "let live = sys::drm_get_crtc(&*self.card, self.controls.crtc.id)?;",
            "sys::drm_atomic_commit(&*self.card, &mut self.restore, sys::AtomicMode::Modeset)",
            "let _ = sys::drm_drop_master(&*self.card);",
            // Plane discovery's reads, each into fixed storage, and the
            // CRTC's and connector's property ids.
            "let ids = sys::drm_plane_ids(card, &mut ids)?;",
            "let plane = sys::drm_plane(card, id, &mut formats)?;",
            "sys::drm_object_properties(card, sys::DrmObject::Plane(plane_id), &mut ids, &mut values)?;",
            "let count = sys::drm_object_properties(card, object, &mut ids, &mut values)?;",
            "let property = sys::drm_property(card, *property_id, &mut bounds)?;",
            "shape.modifier_pairs = sys::drm_property_blob(card, blob_id, &mut blob)",
            "property_ids(card, sys::DrmObject::Crtc(id), [\"ACTIVE\", \"MODE_ID\"])?;",
            "property_ids(card, sys::DrmObject::Connector(id), [\"CRTC_ID\"])?;",
            // The cursor plane's two extents; the plane itself is driven by
            // the commits above.
            "let width = cursor_extent(sys::drm_cursor_cap(&**card, sys::CursorCap::Width))?;",
            "let height = cursor_extent(sys::drm_cursor_cap(&**card, sys::CursorCap::Height))?;",
            "reset_context(&discovery.driver, |op| sys::drm_amdgpu_ctx(&card, op))",
            "reset_state(id, recovering, |op| sys::drm_amdgpu_ctx(&*self.card, op))",
            "sys::drm_compute_supported(card)",
            "sys::drm_map_compute(card, registration.handle, bytes)?;",
            "sys::drm_compute_bind(card, registration.handle, base, bytes)",
            "sys::drm_amdgpu_output(card, size)",
            "sys::drm_map_compute(card, handle, size)?;",
            "sys::drm_compute_bind(card, handle, base, length)",
            "sys::drm_amdgpu_ctx(card, sys::AmdgpuCtx::Allocate)",
            "sys::drm_compute_done(card, ctx, job.fence())",
            "sys::drm_amdgpu_ctx(card, sys::AmdgpuCtx::Query2(ctx))",
            "sys::drm_compute_submit(\n            card,\n            ctx,\n            input.handle,\n            output.registration.handle,\n            bytes,\n            sources,",
            "sys::drm_amdgpu_output(card, bytes).ok()?",
            "sys::drm_map_compute(card, handle, bytes).ok()?",
            "sys::drm_compute_bind(card, handle, base, bytes).ok()?",
            "sys::drm_snapshot_export(card, handle)?",
        ] {
            assert!(drm.contains(call), "drm.rs no longer spells `{call}`");
        }
        // Fifty-three calls including private snapshots, live compute, reset setup and polling, diagnostic
        // GEM creation and close, and the primary test. Nine are discovery's and
        // the open's: `drop_master` once in `open_card`; `drm_resources`,
        // `drm_connector` and `drm_encoder` read twice for two different
        // questions -- "what could be driven" for discovery and "what is being
        // driven right now" for the restore -- and `drm_encoder` a third time
        // inside `crtc_for`'s fallback; and the driver's name.
        //
        // The backend adds fifteen, one per step of its life: take
        // mastership, ask for atomic and the cursor hotspot, and save the
        // CRTC; allocate, map and register each buffer, its cursor images
        // among them, and create the mode blob; commit, through the one
        // `CardCrtc::commit`, and read back; and restore, give back, destroy
        // the blob, unregister and free on the way out. Each release call is
        // reached from a `Drop` and from nowhere else, which is what makes
        // the unwind a property of field order rather than of a path some
        // early return can miss. Plane discovery adds seven reads and the
        // property lookup two, and the cursor plane's two extents two.
        assert_eq!(occurrences(drm, "sys::drm_"), 53);
        // `drm_add_fb` is pinned by COUNT as well as by spelling, because it
        // is the worst of these to get wrong: four bare `u32`s in a row, so
        // swapping width for height, or pitch for handle, type-checks, passes
        // this whole suite, and fails only on a real card. The backend
        // registers each buffer once, at allocation.
        assert_eq!(occurrences(drm, "sys::drm_add_fb("), 1);
        assert_eq!(occurrences(drm, "sys::drm_resources("), 2);
        // Runtime commits, restore, and the diagnostic's test-only
        // primary change from the driven plane's stored property.
        assert_eq!(occurrences(drm, "sys::drm_atomic_commit("), 3);
        assert_eq!(occurrences(drm, "self.commit(request, "), 4);
        assert!(drm.contains("chain.crtc.test(request)"));
        assert!(drm
            .contains(r#"Some(probe) if discovery.driver == "amdgpu" => controls.probe_overlay("#));
        assert_eq!(occurrences(drm, ".test(request)"), 2);
        assert_eq!(occurrences(drm, "sys::AtomicMode::Test"), 2);
        assert!(drm.contains("request.set(self.plane, self.property, u64::from(fb))?;"));
        let production_main = production(MAIN);
        let bar = production(include_str!("bar.rs"));
        assert_eq!(occurrences(bar, "sys::"), 1);
        assert!(bar.contains("crate::sys::available_kib(&directory)"));
        // The copy helper's request and its destination: the two sends of
        // one request, and the memfd, nothing else.
        let copier = production(include_str!("copier.rs"));
        assert_eq!(occurrences(copier, "sys::"), 3);
        assert_eq!(
            occurrences(copier, "sys::send_with_fd(socket, part, descriptor)"),
            1
        );
        assert_eq!(occurrences(copier, "sys::sealed_memfd(bytes)"), 1);
        // The dmabuf format table and the import's dma-buf test, nothing
        // else.
        let dmabuf = production(include_str!("dmabuf.rs"));
        assert_eq!(occurrences(dmabuf, "sys::"), 2);
        assert_eq!(occurrences(dmabuf, "sys::sealed_table(&table_bytes())?"), 1);
        assert_eq!(occurrences(dmabuf, "!sys::is_dma_buf(&plane.fd)"), 1);
        for (name, source) in
            std::iter::once(("main.rs", production_main)).chain(OTHER.iter().copied())
        {
            if matches!(
                name,
                "client.rs"
                    | "bar.rs"
                    | "conn.rs"
                    | "copier.rs"
                    | "dmabuf.rs"
                    | "server.rs"
                    | "input.rs"
                    | "drm.rs"
                    | "session.rs"
                    | "quit_target.rs"
                    | "runtime.rs"
                    | "fence.rs"
            ) {
                continue;
            }
            assert!(
                !source.contains("sys::"),
                "{name} reached a confined syscall outside its reviewed module"
            );
        }
        // A NAMED or ALIASED import defeats the scan above the way a glob does:
        // `use crate::sys as raw;` then `raw::drm_set_crtc(...)` matches
        // nothing it looks for, and a modeset would be reachable from a
        // module that never verified the card it drives. Every reach must be
        // spelled `sys::<wrapper>` where the caller scan can see it — including
        // inside every permitted module, so the module list stays the
        // whole answer to "who can call this".
        for (name, source) in
            std::iter::once(("main.rs", production_main)).chain(OTHER.iter().copied())
        {
            for form in [
                concat!("use", "crate::sys::"),
                concat!("use", "super::sys::"),
                concat!("sys", "as"),
                concat!("sys::", "*"),
            ] {
                assert_eq!(
                    squeezed(source).matches(form).count(),
                    0,
                    "{name} imports out of the syscall module ('{form}')"
                );
            }
        }
        // Extracting the connection made the transport CRATE-VISIBLE: a module
        // that holds a `Connection` reaches `sendmsg`/`recvmsg` through
        // `send_with_fd`/`next`/`take_fd` without ever spelling `sys::`, which
        // is all the scan above looks for. So who may NAME the transport is a
        // roster on the same footing as who may call the syscall, and a new
        // client joins it by amendment rather than by importing.
        const TRANSPORT_USERS: &[&str] = &["client.rs", "conn.rs"];
        for (name, source) in
            std::iter::once(("main.rs", production_main)).chain(OTHER.iter().copied())
        {
            if TRANSPORT_USERS.contains(&name) {
                continue;
            }
            let mut source = squeezed(source);
            if name == "vm_bridge.rs" {
                assert_eq!(
                    source.matches("conn::write_clipboard(").count(),
                    1,
                    "VM clipboard writes must have one bounded transport entry"
                );
                source = source.replace("conn::write_clipboard(", "");
            }
            for form in [concat!("conn", "::"), concat!("conn", "as")] {
                assert_eq!(
                    source.matches(form).count(),
                    0,
                    "{name} reached the Wayland transport ('{form}')"
                );
            }
        }
        let client = include_str!("client.rs");
        let conn = include_str!("conn.rs");
        let server = include_str!("server.rs");
        // The control listener is STARTED, and by the compositor's own run
        // path. Nothing else can see this: `td-ctl help` needs no session, the
        // recipe compares an `exec=` string, and the crate's socket tests
        // build their own listener — so deleting this call left the whole
        // feature dead in the image with every test green. Pinned in the
        // source, as this crate pins what the compiler cannot see.
        assert!(
            production(MAIN).contains(
                "control::serve(\n            path,\n            Arc::clone(&runtime),\n            socket_policy,\n            task_launcher.clone(),\n        )?;"
            ),
            "run_compositor no longer starts the control listener"
        );
        assert_eq!(
            occurrences(production(server), "sys::peer_uid(&stream)"),
            1,
            "private listener peer authentication must have one kernel query"
        );
        assert!(production(server).contains("static NEXT_CLIENT: AtomicU64 = AtomicU64::new(1)"));
        for (name, source) in
            std::iter::once(("main.rs", production_main)).chain(OTHER.iter().copied())
        {
            // This roster includes generated modules without test sections.
            let source = source.split("\n#[cfg(test)]\nmod tests {").next().unwrap();
            assert_eq!(
                occurrences(source, "TransferEndpoint::from_file("),
                usize::from(name == "vm_bridge.rs"),
                "endpoint construction escaped {name}"
            );
            assert_eq!(
                occurrences(source, ".into_file("),
                usize::from(name == "runtime.rs"),
                "endpoint extraction escaped {name}"
            );
        }
        let accept = production(server)
            .split("fn accept_clients(")
            .nth(1)
            .and_then(|source| source.split("fn serve_client(").next())
            .unwrap();
        assert!(
            accept.find("prepare_client_stream").unwrap()
                < accept.find("ClientPermit::acquire").unwrap(),
            "private peer authentication must precede slot admission"
        );
        assert!(
            accept.find("admit_client(").unwrap() < accept.find("thread::Builder").unwrap(),
            "a client must have its descriptors before it has a thread"
        );
        assert_eq!(
            occurrences(production(server), "sys::ReceivedFd::adopt("),
            1,
            "server selection descriptor ownership must have one adoption site"
        );
        // The client that received selection endpoints was td-term's, and it
        // left with td-term: the compositor's own clients adopt none.
        assert_eq!(
            occurrences(production(conn), "sys::ReceivedFd::adopt("),
            0,
            "client selection descriptor adoption returned to the transport"
        );
        assert_eq!(
            occurrences(production(conn), "sys::ReceivedFd::into_file("),
            0,
            "client selection endpoint conversion returned to the transport"
        );
        assert_eq!(
            occurrences(production(client), "sys::ReceivedFd::into_file("),
            0,
            "exact endpoint conversion escaped the client transport module"
        );
        assert_eq!(
            occurrences(production(server), "sys::ReceivedFd::into_file("),
            1,
            "server clipboard endpoints must have one exact conversion site"
        );
        assert_eq!(
            occurrences(
                production(conn),
                "let flags = sys::make_nonblocking(file)?;"
            ),
            1,
            "client selection writes must capture the kernel's status word"
        );
        assert_eq!(
            occurrences(
                production(conn),
                "let restored = sys::restore_status_flags(file, flags);"
            ),
            1,
            "client selection writes must restore the captured status word"
        );
        for source in [production(client), production(server)] {
            assert_eq!(occurrences(source, "sys::make_nonblocking("), 0);
            assert_eq!(occurrences(source, "sys::restore_status_flags("), 0);
        }
        // Scan every family against every module, including other admitted
        // syscall users. The union of the module roster is not confinement.
        const FAMILIES: &[(&[&str], &[&str])] = &[
            (&["sys::recv_with_fds_into("], &["server.rs"]),
            (
                TRANSPORT,
                &["client.rs", "conn.rs", "copier.rs", "server.rs"],
            ),
            (&["sys::sealed_memfd("], &["copier.rs"]),
            (&["sys::sealed_table(", "sys::is_dma_buf("], &["dmabuf.rs"]),
            (PEER_AUTH, &["server.rs", "session.rs", "quit_target.rs"]),
            (&["sys::peer_pidfd("], &["quit_target.rs"]),
            (ABSOLUTE, &["input.rs"]),
            (&["sys::drm_", "sys::parse_drm_event"], &["drm.rs"]),
            (
                &["sys::make_nonblocking", "sys::restore_status_flags"],
                &["conn.rs", "fence.rs"],
            ),
            (&["sys::input_monotonic_clock"], &["input.rs"]),
            (&["sys::monotonic_time"], &["runtime.rs"]),
            (&["sys::available_kib"], &["bar.rs"]),
            (&["sys::poll(", "sys::PollFd"], &["fence.rs"]),
            (&["sys::dma_buf_export_sync_file("], &["server.rs"]),
            (&["server::read_fence("], &["gpu.rs"]),
        ];
        for (name, source) in
            std::iter::once(("main.rs", production_main)).chain(OTHER.iter().copied())
        {
            let source = squeezed(source);
            for (operations, permitted) in FAMILIES {
                if permitted.contains(&name) {
                    continue;
                }
                for operation in *operations {
                    let identifier = operation.trim_end_matches('(');
                    assert!(
                        !source.contains(identifier),
                        "{name} reached {identifier} outside its reviewed family"
                    );
                }
            }
        }
    }

    /// The binary's own `selftest` subcommand, which is what the td-ui-test
    /// RECIPE runs — and which nothing in `cargo test` reached before. A
    /// geometry change that made it fail was invisible here until the recipe
    /// gate said so, twenty minutes later.
    #[test]
    fn the_selftest_subcommand_passes() {
        super::selftest().unwrap();
    }

    /// The fallback is taken for a MISSING card and nothing else: a card that
    /// exists is driven, and one that cannot even be inspected is an error
    /// rather than a quiet switch to fbdev. The existence check is asked only
    /// when there is somewhere to fall back to.
    #[test]
    fn a_link_to_a_vanished_card_is_not_a_machine_without_one() {
        use super::inspect_card;
        use std::io::ErrorKind;

        let root = crate::temp_dir::TempDir::new("td-compositor-card").unwrap();
        let absent = root.path().join("absent");
        assert_eq!(
            inspect_card(&absent).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let dangling = root.path().join("dangling");
        std::os::unix::fs::symlink(root.path().join("gone"), &dangling).unwrap();
        assert_ne!(
            inspect_card(&dangling).unwrap_err().kind(),
            ErrorKind::NotFound
        );
        let card = root.path().join("card");
        std::fs::write(&card, b"").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&card, &link).unwrap();
        inspect_card(&link).unwrap();
    }

    #[test]
    fn the_framebuffer_is_driven_only_when_the_card_is_missing() {
        use super::{select_backend, Backend, OutputDevice};
        use std::io::{Error, ErrorKind};
        use std::path::{Path, PathBuf};

        let card = Path::new("/dev/dri/card0");
        let fb = Path::new("/dev/fb0");
        let with_fallback = OutputDevice::Card {
            card: card.into(),
            fallback: Some(fb.into()),
        };
        assert_eq!(
            select_backend(&with_fallback, |_| Ok(())),
            Ok(Backend::Card(card))
        );
        assert_eq!(
            select_backend(&with_fallback, |_| Err(Error::from(ErrorKind::NotFound))),
            Ok(Backend::Framebuffer(fb))
        );
        let refused = select_backend(&with_fallback, |_| {
            Err(Error::from(ErrorKind::PermissionDenied))
        })
        .unwrap_err();
        assert!(refused.contains("/dev/dri/card0"), "{refused}");
        let asked = |_: &Path| -> std::io::Result<()> { panic!("no fallback, nothing to ask") };
        assert_eq!(
            select_backend(
                &OutputDevice::Card {
                    card: card.into(),
                    fallback: None,
                },
                asked
            ),
            Ok(Backend::Card(card))
        );
        assert_eq!(
            select_backend(&OutputDevice::Framebuffer(PathBuf::from(fb)), asked),
            Ok(Backend::Framebuffer(fb))
        );
    }

    /// The two KMS boot markers, byte for byte: the image's check parses
    /// these lines, so their spelling is an interface.
    #[test]
    fn the_kms_boot_markers_are_one_flushed_line_each() {
        let (chain, _) = crate::drm::testing::chain(4, 3);
        let lit = "driver=virtio_gpu connector=Virtual-1#36 status=connected crtc=35 \
                   encoder=37 mode=4x3@60 name=4x3 preferred=true mm=0x0 \
                   planes=33/primary/f6/p6/z- fb=40,41 modeset=ok atomic=1 primary=33 \
                   cursor=none cursor-plane=none overlay-test=none";
        let mut out = Vec::new();
        super::announce_kms_ready(&mut out, lit, &chain).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("\nTD-COMPOSITOR-KMS-READY {lit} output=4x3 stride=16\n")
        );
        let mut out = Vec::new();
        super::announce_first_flip(&mut out, crate::output::FrameId::FIRST.next()).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "\nTD-COMPOSITOR-FLIP-OK cookie=0x2 flip=ok\n"
        );
    }

    #[test]
    fn the_control_socket_is_a_boundary_like_the_other_three() {
        // The flag and the alias walk, neither of which anything else reaches:
        // `td-ctl help` needs no session, the recipe compares an `exec=`
        // string, and the crate's socket tests build their own listener. With
        // the endpoint dropped from the walk, or the flag storing a path of
        // its own, every other test in this crate stayed green.
        use std::os::unix::fs::symlink;
        use std::path::Path;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "td-compositor-control-parser-{}-{nonce}",
            std::process::id()
        ));
        let actual = root.join("actual");
        let alias = root.join("alias");
        std::fs::create_dir_all(&actual).unwrap();
        symlink(&actual, &alias).unwrap();
        let wayland = actual.join("wayland-0");
        let portal = actual.join("td-portal-wayland-0");
        let ready = actual.join("firefox-window-ready");
        let control = actual.join("td-control");
        let valid = |control: &Path| {
            vec![
                "--framebuffer".into(),
                "/dev/fb0".into(),
                "--input".into(),
                "/dev/input".into(),
                "--socket".into(),
                wayland.to_string_lossy().into_owned(),
                "--portal-socket".into(),
                portal.to_string_lossy().into_owned(),
                "--control-socket".into(),
                control.to_string_lossy().into_owned(),
                "--launcher-client".into(),
                "/bin/td-ui-demo".into(),
                "--terminal-client".into(),
                "/bin/td-term".into(),
                "--application-ready-socket".into(),
                ready.to_string_lossy().into_owned(),
                "--application-app-id".into(),
                "org.mozilla.firefox".into(),
                "--application-content-rgb-a".into(),
                "ff00ff".into(),
                "--application-content-rgb-b".into(),
                "00ff00".into(),
            ]
        };

        // The flag's value reaches the option, resolved — a compositor that
        // bound somewhere else would advertise a path nothing answers on.
        let options = super::parse_run(&valid(&control)).unwrap();
        let resolved_parent = std::fs::canonicalize(&actual).unwrap();
        assert_eq!(
            options.control_socket,
            Some(resolved_parent.join("td-control"))
        );
        // Absent means absent: no socket bound and nothing to reach.
        let mut without = valid(&control);
        let at = without
            .iter()
            .position(|argument| argument == "--control-socket")
            .expect("the flag this test is about");
        without.drain(at..at.saturating_add(2));
        assert_eq!(super::parse_run(&without).unwrap().control_socket, None);

        // All three of its pairs. Four endpoints are six pairs and these are
        // the three the fourth added.
        assert!(super::parse_run(&valid(&wayland)).is_err());
        assert!(super::parse_run(&valid(&portal)).is_err());
        assert!(super::parse_run(&valid(&ready)).is_err());
        // Including under a spelling that resolves onto one of them, which is
        // why the walk compares resolved endpoints rather than argv strings.
        assert!(super::parse_run(&valid(&alias.join("wayland-0"))).is_err());
        assert!(super::parse_run(&valid(&actual.join(".").join("wayland-0"))).is_err());

        // And named twice is a mistake, not a last-one-wins.
        let mut twice = valid(&control);
        twice.push("--control-socket".into());
        twice.push(control.to_string_lossy().into_owned());
        assert!(super::parse_run(&twice).is_err());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn run_parser_requires_every_device_boundary() {
        use std::os::unix::fs::symlink;
        use std::path::Path;
        use std::time::{SystemTime, UNIX_EPOCH};

        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "td-compositor-parser-{}-{nonce}",
            std::process::id()
        ));
        let actual = root.join("actual");
        let alias = root.join("alias");
        std::fs::create_dir_all(&actual).unwrap();
        symlink(&actual, &alias).unwrap();
        let wayland = actual.join("wayland-0");
        let portal = actual.join("td-portal-wayland-0");
        let ready = actual.join("firefox-window-ready");
        let valid = |socket: &Path, portal: &Path, ready: &Path| {
            vec![
                "--framebuffer".into(),
                "/dev/fb0".into(),
                "--input".into(),
                "/dev/input".into(),
                "--socket".into(),
                socket.to_string_lossy().into_owned(),
                "--portal-socket".into(),
                portal.to_string_lossy().into_owned(),
                "--launcher-client".into(),
                "/bin/td-ui-demo".into(),
                "--terminal-client".into(),
                "/bin/td-term".into(),
                "--application-ready-socket".into(),
                ready.to_string_lossy().into_owned(),
                "--application-app-id".into(),
                "org.mozilla.firefox".into(),
                "--application-content-rgb-a".into(),
                "ff00ff".into(),
                "--application-content-rgb-b".into(),
                "00ff00".into(),
            ]
        };
        let options = super::parse_run(&valid(&wayland, &portal, &ready)).unwrap();
        // The authority's card reads the table: no launcher client.
        let mut authority = valid(&wayland, &portal, &ready);
        let client = authority
            .iter()
            .position(|word| word == "--launcher-client")
            .unwrap();
        let mut demo = authority.clone();
        authority.drain(client..client + 2);
        let at = authority
            .iter()
            .position(|word| word == "--terminal-client")
            .unwrap();
        authority[at] = "--terminal-authority".into();
        authority[at + 1] = "stdin".into();
        let remote = super::parse_run(&authority).unwrap();
        assert!(remote.terminal_authority);
        assert!(remote.observer_socket(false).is_none());
        assert!(remote.observer_socket(true).is_some());
        assert!(options.observer_socket(false).is_some());
        assert!(remote.terminal_client.is_none());
        assert!(remote.launcher_client.is_none());
        // The card has no update row: an application updates only from
        // td-software (td-software/DESIGN.md §7).
        let mut update = authority.clone();
        update.extend(["--update-application".into(), "firefox".into()]);
        assert_eq!(
            super::parse_run(&update).err().as_deref(),
            Some("unrecognised argument '--update-application'")
        );
        for value in ["0", "/run/authority", "stdout", ""] {
            let mut invalid = authority.clone();
            invalid[at + 1] = value.into();
            assert!(super::parse_run(&invalid).is_err());
        }
        let mut both = authority.clone();
        both.extend(["--terminal-client".into(), "/bin/td-term".into()]);
        assert!(super::parse_run(&both).is_err());
        let mut duplicated = authority.clone();
        duplicated.extend(["--terminal-authority".into(), "stdin".into()]);
        assert!(super::parse_run(&duplicated).is_err());
        // A launcher client beside the authority is refused.
        let at = demo
            .iter()
            .position(|word| word == "--terminal-client")
            .unwrap();
        demo[at] = "--terminal-authority".into();
        demo[at + 1] = "stdin".into();
        assert!(super::parse_run(&demo).is_err());

        let resolved_parent = std::fs::canonicalize(&actual).unwrap();
        assert_eq!(
            options.output,
            super::OutputDevice::Framebuffer(std::path::PathBuf::from("/dev/fb0"))
        );
        // The card instead of fbdev; the card with fbdev as its fallback; and
        // never neither.
        let fresh = valid(&wayland, &portal, &ready);
        let at = fresh
            .iter()
            .position(|word| word == "--framebuffer")
            .unwrap();
        let mut card = fresh.clone();
        card[at] = "--card".into();
        card[at + 1] = "/dev/dri/card0".into();
        assert_eq!(
            super::parse_run(&card).unwrap().output,
            super::OutputDevice::Card {
                card: std::path::PathBuf::from("/dev/dri/card0"),
                fallback: None,
            }
        );
        let mut both_outputs = fresh.clone();
        both_outputs.extend(["--card".into(), "/dev/dri/card0".into()]);
        assert_eq!(
            super::parse_run(&both_outputs).unwrap().output,
            super::OutputDevice::Card {
                card: std::path::PathBuf::from("/dev/dri/card0"),
                fallback: Some(std::path::PathBuf::from("/dev/fb0")),
            }
        );
        let mut twice = both_outputs.clone();
        twice.extend(["--card".into(), "/dev/dri/card1".into()]);
        assert!(super::parse_run(&twice).is_err());
        let mut neither = fresh;
        neither.drain(at..at + 2);
        assert!(super::parse_run(&neither)
            .err()
            .is_some_and(|error| error.contains("--card or --framebuffer is required")));
        assert_eq!(
            options.launcher_client,
            Some(std::path::PathBuf::from("/bin/td-ui-demo"))
        );
        assert_eq!(
            options.terminal_client,
            Some(std::path::PathBuf::from("/bin/td-term"))
        );
        assert_eq!(options.socket, resolved_parent.join("wayland-0"));
        assert_eq!(
            options.portal_socket,
            resolved_parent.join("td-portal-wayland-0")
        );
        assert_eq!(
            options.application_ready_socket,
            Some(resolved_parent.join("firefox-window-ready"))
        );
        assert_eq!(options.application_content_rgb_a.as_deref(), Some("ff00ff"));
        assert_eq!(options.application_content_rgb_b.as_deref(), Some("00ff00"));
        // The readiness observer is optional, but whole.
        let mut without_observer = valid(&wayland, &portal, &ready);
        without_observer.truncate(without_observer.len() - 8);
        assert!(super::parse_run(&without_observer).is_ok());
        let mut one_content_color = valid(&wayland, &portal, &ready);
        one_content_color.truncate(one_content_color.len() - 2);
        assert!(super::parse_run(&one_content_color).is_err());
        assert_eq!(
            options.application_app_id.as_deref(),
            Some("org.mozilla.firefox")
        );
        // Each device boundary and exactly one launcher mode are required, so
        // dropping one is refused rather than defaulted.
        assert!(super::parse_run(&[
            "--framebuffer".into(),
            "/dev/fb0".into(),
            "--input".into(),
            "/dev/input".into(),
            "--socket".into(),
            "/run/user/1000/wayland-0".into(),
            "--launcher-client".into(),
            "/bin/td-ui-demo".into(),
        ])
        .is_err());
        assert!(super::parse_run(&valid(
            &wayland,
            &portal,
            &actual.join(".").join("wayland-0")
        ))
        .is_err());
        assert!(super::parse_run(&valid(&wayland, &portal, &alias.join("wayland-0"))).is_err());
        assert!(super::parse_run(&valid(&wayland, &wayland, &ready)).is_err());
        assert!(super::parse_run(&valid(&wayland, &ready, &ready)).is_err());
        // The observer is meaningful only as one exact argument set.
        assert!(super::parse_run(&[
            "--framebuffer".into(),
            "/dev/fb0".into(),
            "--input".into(),
            "/dev/input".into(),
            "--socket".into(),
            "/run/user/1000/wayland-0".into(),
            "--launcher-client".into(),
            "/bin/td-ui-demo".into(),
            "--terminal-client".into(),
            "/bin/td-term".into(),
            "--application-ready-socket".into(),
            "/run/user/1000/application-ready".into(),
            "--application-app-id".into(),
            "org.td.demo".into(),
        ])
        .is_err());
        // A launcher client named twice is refused.
        let mut both_modes = valid(&wayland, &portal, &ready);
        both_modes.extend(["--launcher-client".into(), "/bin/td-ui-demo".into()]);
        assert!(super::parse_run(&both_modes).is_err());
        assert!(super::parse_run(&[
            "--framebuffer".into(),
            "/dev/fb0".into(),
            "--input".into(),
            "/dev/input".into(),
            "--socket".into(),
            "/run/user/1000/wayland-0".into(),
            "--terminal-client".into(),
            "/bin/td-term".into(),
        ])
        .is_err());
        // A repeated flag is refused rather than last-one-wins.
        assert!(super::parse_run(&[
            "--framebuffer".into(),
            "/dev/fb0".into(),
            "--input".into(),
            "/dev/input".into(),
            "--socket".into(),
            "/run/user/1000/wayland-0".into(),
            "--launcher-client".into(),
            "/bin/td-ui-demo".into(),
            "--terminal-client".into(),
            "/bin/td-term".into(),
            "--terminal-client".into(),
            "/bin/elsewhere".into(),
        ])
        .is_err());
        assert!(super::parse_run(&[
            "--framebuffer".into(),
            "/dev/fb0".into(),
            "--input".into(),
            "/dev/input".into(),
            "--socket".into(),
            "/run/user/1000/wayland-0".into(),
        ])
        .is_err());
        assert!(super::parse_run(&[
            "--framebuffer".into(),
            "/dev/fb0".into(),
            "--socket".into(),
            "/run/user/1000/wayland-0".into(),
        ])
        .is_err());

        std::fs::remove_dir_all(root).unwrap();
    }

    /// Production locks the session in two places, both in the paired
    /// profile: the generation's first paint, where root's `1a` answer is
    /// enrolled or unavailable (td-login/TOKEN-LOGIN.md, "Session lock"),
    /// and the live entry for `Super+l` and the attention menu's `L`,
    /// and for a lid close and a resume.
    /// The compiler holds the field: the scene's `locked` is private and
    /// `Scene::unlock` only clears it. This pins what the compiler cannot:
    /// `Scene::lock` is the one write of `true`, a new scene starts
    /// unlocked, nothing borrows the field mutably, and every other field
    /// write of a `locked`, in every source, is `false`; `Scene::lock` has
    /// two callers, `Runtime::first_paint` under that condition and
    /// `Runtime::lock_session` under the paired profile, whose one caller
    /// is the evdev adapter's target, reached only from the adapter's
    /// `lock_session`, which needs the paired profile and is reached only
    /// from a key decision the bindings make for `Super+l` and `L`, and
    /// from the suspend entry, which needs the paired profile and a locking
    /// last answer and is reached only from a lid switch's close and an
    /// owed resume lock; and
    /// `first_paint` has one production caller, `run_compositor`, after
    /// the authority's Prepare and first `1a` and in place of its first
    /// repaint, before any input reader or client.
    #[test]
    fn production_locks_at_the_first_paint_and_the_live_entries() {
        let scene = include_str!("scene.rs");
        let entry = "    /// which a source pin holds.\n    \
                     pub(crate) fn lock(&mut self) {\n        self.locked = true;\n";
        assert_eq!(occurrences(scene, "self.locked = true"), 1);
        assert_eq!(occurrences(production(scene), entry), 1);
        // A relock never shows a drained unlock's success.
        let (_, locking) = scene.split_once(entry).unwrap();
        let locking = locking.split_once("\n    }\n").unwrap().0;
        assert_eq!(occurrences(locking, "self.attention_unlocked = false;"), 1);
        assert_eq!(occurrences(scene, "fn lock("), 1);
        assert_eq!(occurrences(scene, "mut self.locked"), 0);
        let ident = |c: char| c.is_alphanumeric() || c == '_';
        // The field's declaration and its one initializer, in Scene::new.
        let fields: Vec<&str> = production(scene)
            .match_indices("locked")
            .filter(|(at, _)| {
                !scene[..*at].ends_with(|c: char| ident(c) || c == '.')
                    && !scene[at + 6..].starts_with(ident)
            })
            .filter_map(|(at, _)| scene[at + 6..].trim_start().strip_prefix(':'))
            .filter(|rest| !rest.starts_with(':'))
            .map(|rest| rest.trim_start().split(',').next().unwrap_or(""))
            .collect();
        assert_eq!(fields, ["bool", "false"]);
        // Nor is the field bound by a pattern: `Self { locked, .. }` or
        // `ref mut locked` would write it with no `.locked` to see.
        for (at, _) in production(scene).match_indices("locked") {
            let before = scene[..at].trim_end();
            let after = scene[at + 6..].trim_start();
            if before.ends_with(ident) && !before.ends_with("mut")
                || scene[at + 6..].starts_with(ident)
            {
                continue;
            }
            let bound = (before.ends_with('{') || before.ends_with(','))
                && (after.starts_with(',') || after.starts_with('}'));
            assert!(
                !bound && !before.ends_with("mut"),
                "scene.rs binds `locked`"
            );
        }
        let sources = OTHER.iter().chain(&[("main.rs", MAIN), ("sys.rs", SYS)]);
        let mut sets = 0;
        for (name, source) in sources {
            let source = source
                .split_once("\n#[cfg(test)]\nmod tests {")
                .map_or(*source, |(body, _)| body);
            for (at, _) in source.match_indices(".locked") {
                let rest = &source[at + 7..];
                if rest.starts_with(ident) {
                    continue;
                }
                let rest = rest.trim_start();
                assert!(!rest.starts_with("|=") && !rest.starts_with("^="), "{name}");
                let Some(value) = rest.strip_prefix('=') else {
                    continue;
                };
                if value.starts_with('=') {
                    continue;
                }
                let value = value.trim_start();
                if *name == "scene.rs" && value.starts_with("true;") {
                    sets += 1;
                } else {
                    assert!(value.starts_with("false;"), "{name}: {value:.40}");
                }
            }
        }
        assert_eq!(sets, 1);
        // `Scene::lock`'s callers: two, both the runtime's.
        let runtime = production(include_str!("runtime.rs"));
        let input = production(include_str!("input.rs"));
        let sources = OTHER.iter().chain(&[("main.rs", MAIN), ("sys.rs", SYS)]);
        for (name, source) in sources {
            let source = source
                .split_once("\n#[cfg(test)]\nmod tests {")
                .map_or(*source, |(body, _)| body);
            let calls = if *name == "runtime.rs" { 2 } else { 0 };
            assert_eq!(occurrences(source, "scene.lock()"), calls, "{name}");
            assert_eq!(occurrences(source, "Scene::lock"), 0, "{name}");
            assert_eq!(
                occurrences(source, "first_paint("),
                (*name == "runtime.rs" || *name == "main.rs") as usize,
                "{name}"
            );
            // The runtime's entry; in input.rs the target's call of it, and
            // the key decision's and the suspend entry's calls of the
            // adapter's entry.
            let live = match *name {
                "runtime.rs" => 1,
                "input.rs" => 4,
                _ => 0,
            };
            // `unlock_session` aside.
            let lock_session = source
                .match_indices("lock_session(")
                .filter(|(at, _)| !source[..*at].ends_with("un"))
                .count();
            assert_eq!(lock_session, live, "{name}");
            // The adapter's entry, and the target method between the two:
            // the trait's refusing default, the evdev target's and the one
            // call, from the adapter's entry.
            let input = *name == "input.rs";
            assert_eq!(
                occurrences(source, "lock_session<"),
                input as usize,
                "{name}"
            );
            assert_eq!(occurrences(source, "fn lock_screen("), 2 * input as usize);
            assert_eq!(occurrences(source, "lock_screen("), 3 * input as usize);
            // Only the bindings decide to lock: two assignments, and the
            // decision's one literal field, `false`; no `lock: true` or
            // `|=` anywhere.
            assert_eq!(occurrences(source, ".lock = "), 2 * input as usize);
            let bare = |needle: &str| {
                source
                    .match_indices(needle)
                    .filter(|(at, _)| !source[..*at].ends_with(ident))
                    .count()
            };
            assert_eq!(bare("lock: true"), 0, "{name}");
            assert_eq!(occurrences(source, ".lock |="), 0, "{name}");
            assert_eq!(bare("lock:"), 2 * input as usize, "{name}");
            assert_eq!(bare("lock: false,"), input as usize, "{name}");
            assert_eq!(bare("lock: bool,"), input as usize, "{name}");
        }
        let first_paint = runtime
            .split_once("    pub(crate) fn first_paint(")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        assert_eq!(occurrences(first_paint, "scene.lock()"), 1);
        // Decided by the answer at connect alone, never the handle's later;
        // its admission byte is the one condition under which a locking
        // answer paints the session first.
        assert!(first_paint.contains(
            "        let locks = connected.is_some_and(|answer| answer.locks() && !answer.admitted());\n        \
             if self.attention_enabled && locks {\n            \
             self.scene.lock();\n            self.desktop.lock_epoch = self.paints.saturating_add(1);\n        }\n        self.try_repaint().map_err(PaintRefused::into_failure)"
        ));
        assert_eq!(occurrences(first_paint, "locks()"), 1);
        assert_eq!(occurrences(first_paint, "admitted()"), 1);
        assert_eq!(occurrences(first_paint, "connected"), 3);
        // The handle is read inside, under the caller's runtime guard.
        assert!(first_paint.contains(
            "        let latest = login.and_then(crate::authority::Login::current);\n        \
             if let Some(rows) = latest.as_ref().or(connected) {"
        ));
        assert_eq!(occurrences(first_paint, "latest"), 2);
        assert_eq!(occurrences(first_paint, "::current"), 1);
        assert_eq!(occurrences(first_paint, "if self.paints != 0 {"), 1);
        // The runtime's live entry: the paired
        // profile, with any attention lifetime already draining.
        let live = "\n    pub(crate) fn lock_session(\n        &mut self,\n        \
                    _origin: &crate::input::EvdevOrigin,\n    ) -> Result<NoticePresentation, String> {\n        \
                    if !self.attention_enabled\n            \
                    || (self.scene.attention_visible() && !self.scene.attention_draining())\n        \
                    {\n            return Err(";
        assert_eq!(occurrences(runtime, live), 1);
        let (before, gated) = runtime.split_once(live).unwrap();
        assert!(!before.trim_end().ends_with("#[cfg(test)]"));
        let gated = gated.split_once("\n    }\n").unwrap().0;
        assert_eq!(occurrences(gated, "self.scene.lock();"), 1);
        // Locked before anything that can fail.
        let (head, _) = gated.split_once("self.scene.lock();").unwrap();
        assert!(!head.contains('?') && !head.contains("let ") && !head.contains("return"));
        // Its one caller, the evdev target, with the adapter's witness.
        let target = input
            .split_once("impl InputTarget for LiveInputTarget {")
            .unwrap()
            .1;
        assert!(target.contains(
            "    fn lock_screen(&mut self) -> Result<crate::runtime::NoticePresentation, String> {\n        \
             self.runtime\n            .lock()\n            .map_err(|_| \"runtime lock poisoned\".to_string())?\n            \
             .lock_session(&EvdevOrigin { _private: () })\n    }"
        ));
        // Every other target refuses.
        assert!(input.contains(
            "    fn lock_screen(&mut self) -> Result<crate::runtime::NoticePresentation, String> {\n        \
             Err(\"no lock surface on this input target\".into())\n    }"
        ));
        // The adapter's entry: the paired profile, an open lifetime ended
        // as Escape ends it, then the lock.
        let adapter = input
            .split_once("\nfn lock_session<T: InputTarget>(\n")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        let (guard, body) = adapter.split_once("    let drained = ").unwrap();
        assert!(guard.contains(
            "    if !bindings.attention_enabled {\n        \
             return Err(\"the lock surface needs the paired profile\".into());\n    }\n"
        ));
        assert!(body.starts_with(
            "if bindings.attention == AttentionState::Open {\n        \
             bindings.attention = AttentionState::Draining;\n        \
             target.drain_attention()\n    } else {\n        Ok(())\n    };\n"
        ));
        // Nothing between the drain and the lock returns, so a failed
        // drain still locks; errors propagate only after it.
        let (before, after) = body
            .split_once("    let locked = target.lock_screen();\n")
            .unwrap();
        assert!(!before.contains('?') && !before.contains("return"));
        assert!(before.contains("bindings.login.lock_notebook();"));
        assert!(after.contains("    drained?;\n    let presentation = locked?;\n"));
        assert_eq!(occurrences(body, "return"), 0);
        // Its one caller: a key decision.
        assert_eq!(
            occurrences(
                input,
                "    if decision.lock {\n        lock_session(runtime, bindings)?;\n    }"
            ),
            1
        );
        // The suspend entry, its other caller: the paired profile
        // and a locking last answer, else nothing, then the adapter's
        // entry, reached from exactly two triggers.
        let suspend = input
            .split_once("\nfn lock_for_suspend<T: InputTarget>(\n")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(suspend.contains(
            "    if !bindings.attention_enabled || !bindings.locks() {\n        \
             return Ok(());\n    }\n"
        ));
        assert_eq!(occurrences(suspend, "lock_session("), 1);
        assert!(suspend.ends_with("    lock_session(&mut *target, bindings).map(|_| ())"));
        assert_eq!(occurrences(input, "lock_for_suspend("), 2);
        // A lid switch's close, from its own reader.
        let lid = input
            .split_once("\nfn read_lid<T: InputTarget>(\n")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert!(lid.contains(
            "            if event.kind == EV_SW && event.code == SW_LID && event.value == LID_CLOSED {\n                \
             let mut bindings = bindings\n                    .lock()\n                    \
             .map_err(|_| \"input bindings lock poisoned\".to_string())?;\n                \
             if let Err(error) = lock_for_suspend(target, &mut bindings) {\n"
        ));
        assert_eq!(occurrences(input, "LID_CLOSED"), 2);
        // Read only where start admits it, on the answer at connect in the
        // paired profile.
        assert_eq!(occurrences(input, "read_lid("), 1);
        let spawn = input
            .split_once("    fn spawn(&self, admission: Admission) -> std::io::Result<()> {\n")
            .unwrap()
            .1;
        assert!(spawn.contains(
            "        if lid {\n            return thread::Builder::new()\n                \
             .name(\"input-lid\".into())\n                .spawn(move || {\n                    \
             let read = read_lid(&path, &mut file, target.as_ref(), bindings.as_ref());\n"
        ));
        // A lid reaches that reader from startup's admitted lids, or from the
        // poll only where startup's decision admits one.
        assert_eq!(occurrences(input, "lid: true,"), 1);
        assert!(input.contains("    for (path, file, device) in lids {\n"));
        assert!(input.contains(
            "        if lid && !self.lid {\n            \
             remember(&mut lock(roster, \"input roster\")?.lids, inode)?;\n            \
             return Ok(Outcome::Drop);\n        }\n"
        ));
        assert!(input.contains(
            "    let mut hotplug = Hotplug::new(input_dir, sysfs, attention_enabled, lid);\n"
        ));
        assert!(input.contains("    open_lids(lid_paths, &mut lids)?;\n"));
        // Each reader, a lid's included, is retired once it returns, by its
        // device's loss only when it ended Ok.
        assert_eq!(
            occurrences(
                input,
                "retire_reader(bindings.as_ref(), roster.as_ref(), device, read.is_ok());"
            ),
            2
        );
        assert!(input.contains(
            "    let lid = lid_admitted(attention_enabled, connected.as_ref());\n    \
             let sysfs = Path::new(SYSFS_INPUT);\n    let mut paths = event_paths(input_dir)?;\n    \
             let mut lid_paths = Vec::new();\n    admit_lids(&mut paths, sysfs, lid, &mut lid_paths)?;\n"
        ));
        assert!(input.contains(
            "    attention_enabled && connected.is_some_and(crate::authority::Answer::locks)\n}"
        ));
        assert_eq!(occurrences(input, "lid_admitted("), 2);
        // An owed resume lock, from the gate, which samples only while the
        // last answer locks.
        let gate = input
            .split_once("    fn gate<T: InputTarget>(\n")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        assert!(
            gate.contains("        if !self.check() {\n            return Ok(());\n        }\n")
        );
        assert!(gate.contains(
            "        if !self.watch().owed {\n            return Ok(());\n        }\n        \
             let locked = lock_for_suspend(target, &mut bindings);\n"
        ));
        let check = input
            .split_once("    fn check(&self) -> bool {\n")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        assert!(check.starts_with(
            "        let locks = self\n            .login\n            .current()\n            \
             .as_ref()\n            .is_some_and(crate::authority::Answer::locks);\n        \
             let mut watch = self.watch();\n        if !locks {\n"
        ));
        // Owed until the session is locked, or the answer no longer locks.
        assert!(gate.contains(
            "        if made || !bindings.locks() {\n            self.watch().owed = false;\n        }\n"
        ));
        // Only a check of the clocks makes a lock owed.
        let watch_check = input
            .split_once("    fn check(&mut self) {\n")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        // `owe` alone sets it, counting the suspend, and only that check
        // calls it.
        assert_eq!(occurrences(watch_check, "self.owe();"), 2);
        assert_eq!(occurrences(input, "self.owe()"), 2);
        assert_eq!(occurrences(input, ".owed = true"), 1);
        assert!(input.contains(
            "    fn owe(&mut self) {\n        if !self.owed {\n            \
             self.resumes = self.resumes.saturating_add(1);\n        }\n        \
             self.owed = true;\n    }\n"
        ));
        assert_eq!(occurrences(input, ".owed |="), 0);
        // The runtime's gate samples the clocks: `holds` checks, the check
        // samples while the answer locks, and the sample compares readings.
        assert!(input.contains(
            "    pub(crate) fn holds(&self) -> bool {\n        let owed = self.check();\n"
        ));
        assert!(check.ends_with("        watch.check();\n        watch.owed"));
        assert!(watch_check.starts_with("        match self.sample() {\n"));
        // A reader gates each batch before routing it, and its teardown
        // before releasing what its device held.
        let reader = input
            .split_once("\nfn read_device_from<T: InputTarget>(\n")
            .unwrap()
            .1
            .split_once("\n}\n")
            .unwrap()
            .0;
        assert_eq!(occurrences(reader, "resume.guard(target, bindings);"), 2);
        let (_, teardown) = reader.split_once("    let cleanup = match (").unwrap();
        assert!(!teardown.contains("resume."));
        assert!(reader
            .split_once("    let cleanup = match (")
            .unwrap()
            .0
            .ends_with("    if let Some(resume) = &resume {\n        resume.guard(target, bindings);\n    }\n    // Both run: a release that failed is the case where the screen is most\n    // likely stale, so it must not be the case that skips the final paint.\n"));
        // The monitor holds the seat for the generation.
        assert!(input.contains(
            "            .spawn(move || resume.monitor(target.as_ref(), bindings.as_ref()))\n"
        ));
        // The runtime withholds a client's paint, focus and input while a
        // lock is owed, and nothing on a private screen; Print captures
        // nothing then either, `Super+q` closes nothing, a client's own
        // fullscreen request changes nothing, and the cursor plane shows
        // nothing, and a staged cursor change, at once or at the frame
        // clock's deadline, does not wait on a withheld paint.
        // The agent handoff checks the same gate on capture and collection.
        // A job failure waits until the desktop can show the notice.
        assert_eq!(occurrences(runtime, "self.resume_withholds()"), 17);
        assert!(runtime
            .split_once("fn job_notice(")
            .unwrap()
            .1
            .split_once("\n    }")
            .unwrap()
            .0
            .contains(
                "self.scene.private_screen() || self.display.asleep() || self.resume_withholds()"
            ));
        assert!(runtime
            .split_once("fn agent_capture_allowed(")
            .unwrap()
            .1
            .split_once("\n    }")
            .unwrap()
            .0
            .contains("!self.resume_withholds()"));
        assert!(runtime.contains(
            "        !self.scene.private_screen() && self.resume.as_ref().is_some_and(|resume| resume.holds())\n"
        ));
        // The backend paints in one place, the repaint, which asks the
        // gate first; the `resume-state` count reads resume detection
        // after the gate and before the paint, and is charged after it.
        assert_eq!(occurrences(runtime, "self.backend.paint("), 1);
        assert_eq!(occurrences(runtime, "self.backend.paint_clipped("), 1);
        assert_eq!(occurrences(runtime, "self.backend.begin_frame("), 0);
        assert_eq!(occurrences(runtime, "self.backend.present("), 0);
        assert_eq!(occurrences(runtime, "self.resume_frames.submitted("), 1);
        let repaint = runtime
            .split_once(
                "    fn try_repaint_with_damage(&mut self, damage: Damage) -> Result<(), PaintRefused> {\n",
            )
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        let seen = "        let seen = (!self.scene.private_screen())\n            \
                    .then(|| self.resume.as_ref().map(|resume| resume.seen()))\n            \
                    .flatten();\n";
        assert!(repaint.contains(seen));
        let at = |needle: &str| repaint.find(needle).unwrap();
        let order = [
            "if self.resume_withholds() {",
            seen,
            "self.backend.paint_clipped(",
            "self.backend.paint(",
            "submission.inspect_err(|_| {\n            self.display.unclip();",
            "self.take_cursor_fault();",
            "self.pointer_handed_back = false;\n        })?;",
            "self.resume_frames.submitted(seen);",
        ];
        for pair in order.windows(2) {
            assert!(at(pair[0]) < at(pair[1]), "{pair:?}");
        }
        // A refused paint is nobody's failure until a caller says it is, so
        // `?` cannot pass one on as text.
        assert_eq!(
            occurrences(production(include_str!("display.rs")), "From<PaintRefused>"),
            0
        );
        // Resume detection exists in the paired profile alone.
        assert_eq!(occurrences(input, "Resume::new("), 1);
        assert!(input.contains("    let resume = attention_enabled.then(|| {\n"));
        // Which the bindings make for `Super+l` in the paired profile
        // before the sheet's and launcher's capture, and for the menu's
        // `L`, each only while the last `1a` answer locks.
        let feed = input
            .split_once("    fn feed_device(")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        let super_l = "        if self.attention_enabled\n            && event.code == KEY_L\n            \
                       && (self.pressed(KEY_LEFTMETA) || self.pressed(KEY_RIGHTMETA))\n        {\n            \
                       self.consume(physical);\n            decision.lock = self.locks();\n";
        let at = |needle: &str| feed.find(needle).unwrap();
        assert!(at(super_l) < at("        if self.help_open {"));
        assert!(at(super_l) < at("        if self.launcher_open {"));
        let select = input
            .split_once("    fn select(")
            .unwrap()
            .1
            .split_once("\n    }\n")
            .unwrap()
            .0;
        assert!(select.contains(
            "            KEY_L => {\n                self.secret_selected = true;\n                \
             if self.locks() {\n                    decision.lock = true;\n"
        ));
        assert!(input.contains(
            "    fn locks(&self) -> bool {\n        self.login\n            .current()\n            \
             .as_ref()\n            .is_some_and(crate::authority::Answer::locks)\n    }"
        ));
        // The first paint's one caller, in place of the first repaint.
        let run = MAIN
            .split_once("fn run_compositor(")
            .unwrap()
            .1
            .split_once("fn selftest(")
            .unwrap()
            .0;
        assert_eq!(occurrences(run, ".first_paint("), 1);
        assert_eq!(occurrences(run, "repaint("), 0);
        assert!(run.contains(".first_paint(connected.as_ref(), login.as_ref())?;"));
        // Nothing reads the handle before the guard is taken.
        assert_eq!(occurrences(run, "current"), 0);
        let at = |needle: &str| run.find(needle).unwrap();
        assert!(at("authority::Launcher::connect()") < at("runtime::watch_login("));
        assert!(at("runtime::watch_login(") < at(".first_paint("));
        assert!(at(".first_paint(") < at("input::start("));
        assert!(at(".first_paint(") < at("server::serve("));
        // The answer is the authority's at connect, which nothing else
        // sets, and the direct profile has none.
        assert!(run.contains(
            "            (Some(authority.login()), authority.connected())\n        }\n        \
             launcher::LaunchBackend::Direct(_) => (None, None),"
        ));
        assert_eq!(occurrences(run, "connected"), 3);
        assert!(at("authority.connected()") < at("runtime::watch_login("));
        let authority = production(AUTHORITY);
        assert_eq!(occurrences(authority, "connected: Some(connected),"), 1);
        assert_eq!(occurrences(authority, "connected:"), 3);
        assert!(authority.contains(
            "    pub(crate) fn connected(&self) -> Option<Answer> {\n        self.connected.clone()\n    }"
        ));
        assert_eq!(
            occurrences(
                authority,
                "let (poll, connected) = open_session(&mut wire, &login)?;"
            ),
            1
        );
    }

    /// Elevation consent (DESIGN.md, "Elevation consent"): `B` asks root
    /// for a rollback in every build, and `H` for the queued hostname
    /// change; and an elevation's or an update's one
    /// commit, root's exact description, follows only the approving Enter
    /// the evdev adapter offers, as a login disclosure step's receipt
    /// does. What a runtime test cannot see is held here: that no
    /// test-only switch decides `B` or `H`, that the first counted press
    /// alone decides, and that no other path confirms.
    #[test]
    fn b_and_h_select_elevations_and_only_an_approving_enter_commits_one() {
        let input = production(include_str!("input.rs"));
        let client = production(include_str!("secret_client.rs"));
        let body = |source: &'static str, head: &str| -> &'static str {
            source
                .split_once(head)
                .unwrap()
                .1
                .split_once("\n    }\n")
                .unwrap()
                .0
        };
        // `B` and `H`: the lifetime's one selection, root's rollback
        // and the queued hostname change, in every build; no
        // test-only switch decides either.
        let select = body(input, "    fn select(");
        assert!(select
            .contains("            KEY_B => Some(Selection::Elevation(Elevation::Rollback)),\n"));
        assert!(select
            .contains("            KEY_H => Some(Selection::Elevation(Elevation::Hostname)),\n"));
        assert_eq!(occurrences(select, "KEY_H"), 1);
        assert_eq!(occurrences(input, "Selection::Elevation("), 2);
        assert_eq!(occurrences(input, "Elevation::Hostname"), 1);
        assert_eq!(occurrences(input, "rollback_wired"), 0);
        assert_eq!(occurrences(input, "rollback: bool"), 0);
        // A counted press is any fresh key but a modifier or Escape, and it
        // is Enter only under no Control, Alt or Super, offered only on the
        // open screen after the selection.
        let press = body(
            input,
            "    fn approval_press(&self, code: u16) -> Option<crate::secret_client::ApprovalPress> {\n",
        );
        assert!(press.contains(
            "        if code == KEY_ESC || MODIFIER_KEYS.contains(&code) {\n            \
             return None;\n        }\n"
        ));
        assert!(press.contains(
            "        let modified = held(KEY_LEFTCTRL, KEY_RIGHTCTRL)\n            \
             || held(KEY_LEFTALT, KEY_RIGHTALT)\n            \
             || held(KEY_LEFTMETA, KEY_RIGHTMETA);\n        \
             Some(if code == KEY_ENTER && !modified {\n            \
             ApprovalPress::Enter\n        } else {\n            \
             ApprovalPress::Other\n        })"
        ));
        assert!(!press.contains("KEY_KP"));
        let feed = body(input, "    fn feed_device(");
        assert_eq!(occurrences(feed, ".approval_press(event.code)"), 1);
        assert!(feed.contains(
            "            if self.attention == AttentionState::Open\n                \
             && readable\n                && chosen\n                \
             && !attention_held\n                && event.value == KEY_PRESS\n            {\n                \
             decision.field = self.field_key(event.code).map(|key| (key, event.timestamp));\n                \
             decision.approval = self\n"
        ));
        assert_eq!(occurrences(input, "decision.approval ="), 1);
        // The attempt's one caller, the evdev target, with the adapter's
        // witness; the trait's default takes none.
        assert_eq!(occurrences(input, ".approve("), 1);
        let target = input
            .split_once("impl InputTarget for LiveInputTarget {")
            .unwrap()
            .1;
        assert!(target.contains(
            "            Some(attempt) => attempt.approve(&EvdevOrigin { _private: () }, press, timestamp),\n"
        ));
        assert!(input.contains(
            "    fn approval_press(\n        &mut self,\n        \
             _press: crate::secret_client::ApprovalPress,\n        \
             _timestamp: u128,\n    ) -> Result<bool, String> {\n        Ok(false)\n    }\n"
        ));
        for (name, source) in std::iter::once(("main.rs", MAIN)).chain(OTHER.iter().copied()) {
            let source = source
                .split_once("\n#[cfg(test)]\nmod tests {")
                .map_or(source, |(body, _)| body);
            if !matches!(name, "input.rs" | "secret_client.rs") {
                for reach in [
                    "approve(",
                    "approval_press(",
                    "ApprovalPress",
                    "Elevation::",
                ] {
                    assert!(!source.contains(reach), "{name}: {reach}");
                }
            }
        }
        // The client: an elevation or an update commits only once
        // confirmed, and only an approving Enter, or a whole-disk
        // installation's Enter, confirms.
        assert!(client.contains(
            "    fn confirms(&self) -> bool {\n        \
             matches!(self, Self::Install | Self::Elevation(_))\n    }\n"
        ));
        assert!(client.contains(
            "        if !self.active() || (self.selection.confirms() && !self.confirmed.load(Ordering::SeqCst)) {\n            \
             return false;\n        }\n"
        ));
        assert_eq!(occurrences(client, "confirmed.store(true"), 2);
        assert!(client.contains("pub(crate) const APPROVAL_SETTLE: u128 = 500_000_000;\n"));
        let approve = body(client, "    pub fn approve(");
        // The first counted press on that exact prompt decides it, once;
        // after an approving Enter only a key stamped before it, read before
        // the commit, can still end it.
        assert!(approve.contains(
            "            let Some(presented) = presentation.as_mut().filter(|presented| {\n                \
             presented.request.awaits_approval() && self.answers(&runtime, presented, timestamp)\n            \
             }) else {\n"
        ));
        assert!(approve.contains(
            "            if presented.decided {\n                \
             let earlier = press == ApprovalPress::Other\n                    \
             && presented.approved_at.is_some_and(|at| timestamp < at);\n                \
             if !earlier {\n                    return Ok(false);\n                }\n"
        ));
        assert!(approve.contains(
            "                if self\n                    .state\n                    \
             .compare_exchange(ACTIVE, CANCELLED, Ordering::SeqCst, Ordering::SeqCst)\n                    \
             .is_err()\n                {\n                    return Ok(false);\n                }\n"
        ));
        assert!(approve.contains(
            "            presented.decided = true;\n            \
             let settled = presented\n                .after\n                \
             .checked_add(APPROVAL_SETTLE)\n                \
             .is_some_and(|settled| timestamp >= settled);\n            \
             let approved = press == ApprovalPress::Enter && settled;\n            \
             if approved {\n                \
             presented.approved_at = Some(timestamp);\n                \
             self.confirmed.store(true, Ordering::SeqCst);\n            }\n            !approved\n"
        ));
        assert!(approve.contains("        if ended {\n            self.cancel();\n        }\n"));
        assert!(approve.contains(
            "        if !matches!(\n            self.selection,\n            \
             Selection::Install | Selection::Elevation(_) | Selection::Login(_)\n        \
             ) || !self.active()\n"
        ));
        // Root's description alone says which prompts await approval: the
        // presented prompt's keeping, the press's check and a login step's
        // receipt.
        assert_eq!(occurrences(client, "awaits_approval()"), 3);
        // A login disclosure step's receipt goes only once Enter approved
        // that exact prompt; any other step's follows its presentation.
        let tick = body(client, "    fn tick_login(");
        assert!(tick.contains(
            "                if login.shown.as_ref() == Some(&description)\n                    \
             && (!description.awaits_approval() || login.attempt.approved(&description))\n                    \
             && login.attempt.active()\n"
        ));
        assert_eq!(occurrences(client, ".approved("), 1);
        let approved = body(client, "    fn approved(");
        assert!(approved.contains(
            "        self.confirmed.load(Ordering::SeqCst)\n            \
             && self.presentation.lock().is_ok_and(|presented| {\n"
        ));
        assert!(approved.contains(".is_some_and(|presented| presented.request == *request)"));
        let confirm = body(client, "    pub fn confirm_install(");
        assert!(confirm.contains(
            "            if matches!(presented.request.operation(), Operation::InstallDisk { .. })\n                \
             && self.answers(&runtime, presented, timestamp)\n"
        ));
        let answers = body(client, "    fn answers(");
        assert!(answers.contains(
            "        timestamp > presented.after\n            && self.active()\n            \
             && runtime.attention_request_visible(&presented.request)"
        ));
        // Its commit is the pending description itself, after the CAS.
        let tick = body(client, "    pub fn tick(");
        assert!(tick.contains(
            "                if pending.attempt.commit() {\n                    \
             pending.committed = true;\n                    let mut bytes = vec![0x14];\n                    \
             bytes.extend_from_slice(&pending.request.encode());\n"
        ));
        assert!(tick.contains(
            "                if pending.attempt.selection.confirms()\n                    \
             && pending.attempt.active()\n                    \
             && !pending.attempt.confirmed.load(Ordering::SeqCst)\n                {\n                    \
             return Ok(());\n                }\n"
        ));
    }
}
