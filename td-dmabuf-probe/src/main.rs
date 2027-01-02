//! td-dmabuf-probe: the guest client of the dmabuf boot check
//! (`DESIGN.md`). It runs as root in a test boot, opens vgem's card node,
//! drops to the human's identity, and drives `zwp_linux_dmabuf_v1` with
//! vgem's dumb buffers and fences: the import, a commit held on a fence and
//! released by it, CPU composition read back from the compositor's
//! `dmabuf` report, a replaced buffer's release, and each hostile client
//! the plan names, while a well-behaved client keeps drawing. Finally it
//! checks frame and build progress under CPU load. Each proof is one
//! `TD-DMABUF-` line on standard output; the last is `TD-DMABUF-OK`,
//! or `TD-DMABUF-FAIL` with why.
#![deny(unsafe_code)]

mod conn;
mod fail;
mod load;
mod report;
mod say;
mod sys;
mod sysfs;
mod wire;

use conn::{Conn, Outcome};
use fail::{Fail, Res};
use say::say;
use std::fs::File;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use wire::Request;

/// The buffers' side, in pixels.
const SIZE: u32 = 64;
/// Bytes a row of `SIZE` XRGB8888 pixels takes.
const ROW: u32 = SIZE * 4;
const XRGB8888: u32 = 0x3432_5258;
const NV12: u32 = 0x3231_564e;
const MOD_LINEAR: u64 = 0;
const MOD_INVALID: u64 = 0x00ff_ffff_ffff_ffff;
/// The ids the compositor gives objects it creates start here.
const SERVER_IDS: u32 = 0xff00_0000;

/// Each buffer's one colour, `0x00RRGGBB`, which the report reads back.
const PIXEL_A: u32 = 0x00ff_3366;
const PIXEL_B: u32 = 0x0033_cc99;
const PIXEL_UNSHOWN: u32 = 0x0011_2233;
const PIXEL_U: u32 = 0x0044_5566;
const PIXEL_P: u32 = 0x0077_8899;
const PIXEL_F0: u32 = 0x00aa_5500;
const PIXEL_F1: u32 = 0x0000_aa55;
const PIXEL_W: u32 = 0x0080_8080;

/// Requests and events by opcode.
const COMPOSITOR_CREATE_SURFACE: u16 = 0;
const SURFACE_ATTACH: u16 = 1;
const SURFACE_DAMAGE: u16 = 2;
const SURFACE_FRAME: u16 = 3;
const SURFACE_COMMIT: u16 = 6;
const SUBCOMPOSITOR_GET_SUBSURFACE: u16 = 1;
const WM_BASE_GET_XDG_SURFACE: u16 = 2;
const XDG_SURFACE_GET_TOPLEVEL: u16 = 1;
const TOPLEVEL_SET_TITLE: u16 = 2;
const TOPLEVEL_SET_APP_ID: u16 = 3;
const DMABUF_CREATE_PARAMS: u16 = 1;
const DMABUF_GET_DEFAULT_FEEDBACK: u16 = 2;
const PARAMS_DESTROY: u16 = 0;
const PARAMS_ADD: u16 = 1;
const PARAMS_CREATE: u16 = 2;
const PARAMS_CREATE_IMMED: u16 = 3;
const PARAMS_CREATED: u16 = 0;
const PARAMS_FAILED: u16 = 1;
const XDG_SURFACE_CONFIGURE: u16 = 0;
const BUFFER_RELEASE: u16 = 0;
const FEEDBACK_DONE: u16 = 0;
const FEEDBACK_MAIN_DEVICE: u16 = 2;
/// `zwp_linux_buffer_params_v1` errors.
const INVALID_FORMAT: u32 = 4;
const OUT_OF_BOUNDS: u32 = 6;
const INVALID_WL_BUFFER: u32 = 7;
/// One pixel past the compositor's largest surface side (16384).
const OVERSIZED: u32 = 16_385;
/// A square vgem buffer's side whose 32-bit pixels, 256 MiB, pass what one
/// client may hold of any GPU buffer budget under 512 MiB; the check's guest
/// has 256 MiB.
const HUGE_SIDE: u32 = 8192;
/// The hoard: buffers of 32 MiB each, 512 MiB in all, twice that budget.
const HOARD: usize = 16;
const HOARD_SIDES: (u32, u32) = (4096, 2048);

/// The compositor's fence bound and how far either side of it an expiry
/// may land; the copy bound's three failures likewise.
const FENCE_BOUND_MS: u128 = 3000;
const EXPIRY_EARLIEST_MS: u128 = 2500;
const EXPIRY_LATEST_MS: u128 = 7000;
const REWRITE_EARLIEST_MS: u128 = 2500;
const REWRITE_LATEST_MS: u128 = 12000;
/// The longest a well-behaved client may wait for a frame, or the
/// control socket for an answer, while a hostile client misbehaves.
const RESPONSIVE_MS: u64 = 2000;
/// Commits a flooding client sends behind one held on a fence.
const FLOOD_COMMITS: u32 = 40;
/// The compositor's bound on one client's objects, and how many a
/// connection holds once open and bound: the display, the registry and
/// four globals.
const MAX_OBJECTS: u32 = 16_384;
const BOUND_OBJECTS: u32 = 6;
const CALLBACK_DONE: u16 = 0;

fn main() -> ExitCode {
    let code = match run() {
        Ok(()) => {
            say!("TD-DMABUF-OK");
            ExitCode::SUCCESS
        }
        Err(fail) => {
            say!("TD-DMABUF-FAIL {fail}");
            ExitCode::FAILURE
        }
    };
    // Last, pass or fail: the check stops the guest on it.
    say!("TD-DMABUF-END");
    code
}

/// What every step reaches: vgem's card node, the sockets, and the
/// control client's answers, counted to show it kept answering.
struct Probe<'a> {
    card: &'a File,
    wayland: &'a Path,
    control: &'a Path,
    answers: AtomicU64,
    slowest_answer_ms: AtomicU64,
}

fn after(duration: Duration) -> Res<Instant> {
    Instant::now()
        .checked_add(duration)
        .ok_or(Fail::new("a deadline overflowed"))
}

fn secs(count: u64) -> Res<Instant> {
    after(Duration::from_secs(count))
}

fn millis(since: Instant) -> u128 {
    since.elapsed().as_millis()
}

fn number(text: Option<std::ffi::OsString>, what: &'static str) -> Res<u32> {
    text.as_deref()
        .and_then(|text| text.to_str())
        .and_then(|text| text.parse().ok())
        .ok_or(Fail::new(what))
}

fn run() -> Res<()> {
    let mut args = std::env::args_os().skip(1);
    let uid = number(
        args.next(),
        "usage: td-dmabuf-probe UID GID WAYLAND CONTROL",
    )?;
    let gid = number(
        args.next(),
        "usage: td-dmabuf-probe UID GID WAYLAND CONTROL",
    )?;
    let wayland = PathBuf::from(args.next().ok_or(Fail::new("no Wayland socket named"))?);
    let control = PathBuf::from(args.next().ok_or(Fail::new("no control socket named"))?);
    load::join_session()?;
    let vgem = sysfs::vgem(Path::new("/sys/class/drm")).map_err(Fail::new)?;
    let card_path = Path::new("/dev/dri").join(vgem.card.as_str());
    let render_path = Path::new("/dev/dri").join(vgem.render.as_str());
    let render = root_only(&render_path)?;
    root_only(&card_path)?;
    let card = File::options()
        .read(true)
        .write(true)
        .open(&card_path)
        .map_err(|e| Fail::io("open vgem's card node as root", &e))?;
    sys::drop_to(uid, gid).map_err(|e| Fail::io("drop to the human's identity", &e))?;
    for node in [&render_path, &card_path] {
        match File::open(node) {
            Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {}
            Err(error) => return Err(Fail::io("open a vgem node after the drop", &error)),
            Ok(_) => return Err(Fail::new("the human's identity opened a vgem node")),
        }
    }
    say!(
        "TD-DMABUF-NODES card={} render={} owner=0:0 mode=0600 human-open=refused",
        vgem.card.as_str(),
        vgem.render.as_str()
    );
    let probe = Probe {
        card: &card,
        wayland: &wayland,
        control: &control,
        answers: AtomicU64::new(0),
        slowest_answer_ms: AtomicU64::new(0),
    };
    let mut main = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut main)?;
    device(&mut main, &ids, render, vgem.render.as_str())?;
    let window = toplevel(&mut main, &ids, "td-dmabuf-probe-main")?;
    let [(a, first), (b, second)] = composite(&probe, &mut main, &ids, window)?;
    let stop = AtomicBool::new(false);
    let frames = AtomicU64::new(0);
    let gap = AtomicU64::new(0);
    let hostile = std::thread::scope(|scope| -> Res<()> {
        let witness = std::thread::Builder::new()
            .spawn_scoped(scope, || witness(&probe, &stop, &frames, &gap))
            .map_err(|e| Fail::io("start the well-behaved client", &e))?;
        // The witness draws a first frame before any hostile client starts.
        let started = secs(10)?;
        while frames.load(Ordering::Relaxed) == 0 && Instant::now() < started {
            std::thread::sleep(Duration::from_millis(20));
        }
        let result = if frames.load(Ordering::Relaxed) == 0 {
            Err(Fail::new("the well-behaved client drew no first frame"))
        } else {
            hostile_imports(&probe, &mut main, &ids)
                .and_then(|()| hostile_fatal(&probe))
                .and_then(|()| budget(&probe))
                .and_then(|()| unsignalled(&probe))
                .and_then(|()| rewrite(&probe))
                .and_then(|()| flood(&probe))
        };
        stop.store(true, Ordering::Relaxed);
        let witnessed = witness
            .join()
            .map_err(|_| Fail::new("the well-behaved client panicked"))?;
        result.and(witnessed)
    });
    hostile?;
    let frames = frames.load(Ordering::Relaxed);
    let gap = gap.load(Ordering::Relaxed);
    let answers = probe.answers.load(Ordering::Relaxed);
    let slowest = probe.slowest_answer_ms.load(Ordering::Relaxed);
    if frames < 10 || gap > RESPONSIVE_MS || slowest > RESPONSIVE_MS {
        return Err(Fail::with(
            "the well-behaved client or control socket stalled",
            gap.max(slowest),
        ));
    }
    say!(
        "TD-DMABUF-WITNESS frames={frames} max-gap-ms={gap} ctl-answers={answers} ctl-max-ms={slowest}"
    );
    // The first connection outlived every hostile one and still shows B.
    main.sync(secs(5)?).and_then(expect_got)?;
    let shown = await_window(&probe, &mut main, "td-dmabuf-probe-main", |w| {
        w.pixel == Some(PIXEL_B)
    })?;
    if !shown.dmabuf {
        return Err(Fail::new("the first window no longer shows its dmabuf"));
    }
    // Keep load out of the hostile clients' timing bounds. Each new frame
    // must also change the pixel, starting with A over the B just seen.
    let (cpus, frames) = load::run(|frame| {
        let (buffer, pixel) = if frame % 2 == 0 {
            (first, PIXEL_A)
        } else {
            (second, PIXEL_B)
        };
        let callback = show(&mut main, window, buffer)?;
        expect_got(main.done(callback, secs(10)?)?)?;
        await_window(&probe, &mut main, "td-dmabuf-probe-main", |w| {
            w.dmabuf && w.pixel == Some(pixel)
        })?;
        Ok(())
    })?;
    say!("TD-DMABUF-LOAD cpus={cpus} frames={frames} initramfs=ok");
    drop((a, b));
    Ok(())
}

/// A vgem node as the kernel makes it: a character device, root's, 0600.
/// Returns its `dev_t`.
fn root_only(node: &Path) -> Res<u64> {
    let metadata = std::fs::metadata(node).map_err(|e| Fail::io("stat a vgem node", &e))?;
    if !metadata.file_type().is_char_device() {
        return Err(Fail::new("a vgem node is not a character device"));
    }
    if metadata.uid() != 0 || metadata.gid() != 0 || metadata.mode() & 0o7777 != 0o600 {
        return Err(Fail::with(
            "a vgem node is not root:root 0600",
            u64::from(metadata.mode()),
        ));
    }
    Ok(metadata.rdev())
}

fn expect_got(outcome: Outcome<()>) -> Res<()> {
    match outcome {
        Outcome::Got(()) => Ok(()),
        Outcome::Error { code, .. } => Err(Fail::with("a protocol error", u64::from(code))),
        Outcome::Closed => Err(Fail::new("the compositor closed a connection")),
        Outcome::TimedOut => Err(Fail::new("an answer timed out")),
    }
}

/// The globals bound on one connection.
#[derive(Clone, Copy)]
struct Ids {
    compositor: u32,
    subcompositor: u32,
    wm_base: u32,
    dmabuf: u32,
}

impl Ids {
    fn bind(conn: &mut Conn) -> Res<Ids> {
        let globals = conn.globals;
        let compositor = globals.compositor.ok_or(Fail::new("no wl_compositor"))?;
        let subcompositor = globals
            .subcompositor
            .ok_or(Fail::new("no wl_subcompositor"))?;
        let wm_base = globals.wm_base.ok_or(Fail::new("no xdg_wm_base"))?;
        let dmabuf = globals
            .dmabuf
            .ok_or(Fail::new("zwp_linux_dmabuf_v1 is not advertised"))?;
        if dmabuf.1 < 4 {
            return Err(Fail::with(
                "zwp_linux_dmabuf_v1 is below version 4",
                u64::from(dmabuf.1),
            ));
        }
        Ok(Ids {
            compositor: conn.bind(compositor, "wl_compositor", 4)?,
            subcompositor: conn.bind(subcompositor, "wl_subcompositor", 1)?,
            wm_base: conn.bind(wm_base, "xdg_wm_base", 1)?,
            dmabuf: conn.bind(dmabuf, "zwp_linux_dmabuf_v1", 4)?,
        })
    }
}

/// The default feedback's `main_device` is vgem's render node.
fn device(conn: &mut Conn, ids: &Ids, render: u64, name: &str) -> Res<()> {
    let feedback = conn.new_id();
    conn.send(Request::new(ids.dmabuf, DMABUF_GET_DEFAULT_FEEDBACK).uint(feedback))?;
    let mut main_device = None;
    let done = conn.wait(secs(5)?, |event| {
        if event.object != feedback {
            return None;
        }
        if event.opcode == FEEDBACK_MAIN_DEVICE {
            main_device = event
                .args()
                .array()
                .and_then(|bytes| bytes.first_chunk::<8>())
                .map(|bytes| u64::from_ne_bytes(*bytes));
        }
        (event.opcode == FEEDBACK_DONE).then_some(())
    })?;
    expect_got(done)?;
    let main_device = main_device.ok_or(Fail::new("the feedback named no main device"))?;
    if main_device != render {
        return Err(Fail::with(
            "main_device is not vgem's render node",
            main_device,
        ));
    }
    let (major, minor) = device::device_numbers(main_device);
    say!("TD-DMABUF-DEVICE main_device={major}:{minor} vgem={name}");
    Ok(())
}

#[path = "../../td-fs/src/device.rs"]
mod device;

/// A mapped xdg toplevel's surface.
#[derive(Clone, Copy)]
struct Window {
    surface: u32,
}

/// A toplevel named `app_id`, configured and acknowledged.
fn toplevel(conn: &mut Conn, ids: &Ids, app_id: &str) -> Res<Window> {
    let surface = conn.new_id();
    conn.send(Request::new(ids.compositor, COMPOSITOR_CREATE_SURFACE).uint(surface))?;
    let xdg_surface = conn.new_id();
    conn.track_xdg_surface(xdg_surface)?;
    conn.send(
        Request::new(ids.wm_base, WM_BASE_GET_XDG_SURFACE)
            .uint(xdg_surface)
            .uint(surface),
    )?;
    let toplevel = conn.new_id();
    conn.send(Request::new(xdg_surface, XDG_SURFACE_GET_TOPLEVEL).uint(toplevel))?;
    conn.send(Request::new(toplevel, TOPLEVEL_SET_APP_ID).string(app_id))?;
    conn.send(Request::new(toplevel, TOPLEVEL_SET_TITLE).string(app_id))?;
    conn.send(Request::new(surface, SURFACE_COMMIT))?;
    // Every wait acknowledges a configure before it looks at the event.
    let configured = conn.wait(secs(10)?, |event| {
        (event.object == xdg_surface && event.opcode == XDG_SURFACE_CONFIGURE).then_some(())
    })?;
    expect_got(configured)?;
    if conn.configures(xdg_surface) == 0 {
        return Err(Fail::new("a toplevel's configure was not acknowledged"));
    }
    Ok(Window { surface })
}

/// Wait until `buffer` has been released at least once; every wait counts
/// a release before it looks at the event.
fn released(conn: &mut Conn, buffer: u32, deadline: Instant) -> Res<()> {
    if conn.releases(buffer) > 0 {
        return Ok(());
    }
    expect_got(conn.wait(deadline, |event| {
        (event.object == buffer && event.opcode == BUFFER_RELEASE).then_some(())
    })?)
}

/// A vgem dumb buffer exported as a dmabuf and filled with one colour.
struct Bo {
    handle: u32,
    pitch: u32,
    fd: OwnedFd,
}

fn bo(card: &File, width: u32, height: u32, pixel: u32) -> Res<Bo> {
    let (bo, size) = unfilled(card, width, height)?;
    sys::fill(&bo.fd, size, pixel).map_err(|e| Fail::io("fill a dumb buffer", &e))?;
    Ok(bo)
}

/// The same, never written: vgem's shmem pages are made only when touched,
/// so a large one costs the guest nothing. Returns its size, the exporter's.
fn unfilled(card: &File, width: u32, height: u32) -> Res<(Bo, u64)> {
    let dumb = sys::create_dumb(card, width, height)
        .map_err(|e| Fail::io("create a vgem dumb buffer", &e))?;
    let fd = sys::export(card, dumb.handle).map_err(|e| Fail::io("export a dumb buffer", &e))?;
    Ok((
        Bo {
            handle: dumb.handle,
            pitch: dumb.pitch,
            fd,
        },
        dumb.size,
    ))
}

/// How an import ended.
#[derive(Debug, Eq, PartialEq)]
enum Import {
    Buffer(u32),
    Failed,
    Error(u32),
    Closed,
}

/// The plane `zwp_linux_buffer_params_v1` is asked to import.
struct Plane<'a, F: AsRawFd> {
    fd: &'a F,
    stride: u32,
    modifier: u64,
    width: u32,
    height: u32,
    format: u32,
}

/// Any descriptor offered as one linear XRGB8888 plane of `SIZE` square.
fn plane<F: AsRawFd>(fd: &F) -> Plane<'_, F> {
    Plane {
        fd,
        stride: ROW,
        modifier: MOD_LINEAR,
        width: SIZE,
        height: SIZE,
        format: XRGB8888,
    }
}

impl<'a> Plane<'a, OwnedFd> {
    fn of(bo: &'a Bo) -> Plane<'a, OwnedFd> {
        Plane {
            fd: &bo.fd,
            stride: bo.pitch,
            modifier: MOD_LINEAR,
            width: SIZE,
            height: SIZE,
            format: XRGB8888,
        }
    }
}

/// Offer one plane and ask for a buffer: `create`, answered `created` or
/// `failed`, or `create_immed`, proven by a round trip.
fn import<F: AsRawFd>(
    conn: &mut Conn,
    ids: &Ids,
    plane: &Plane<'_, F>,
    immed: bool,
) -> Res<Import> {
    let params = conn.new_id();
    conn.send(Request::new(ids.dmabuf, DMABUF_CREATE_PARAMS).uint(params))?;
    conn.send_fd(
        Request::new(params, PARAMS_ADD)
            .uint(0)
            .uint(0)
            .uint(plane.stride)
            .uint((plane.modifier >> 32) as u32)
            .uint(plane.modifier as u32),
        plane.fd,
    )?;
    let deadline = secs(5)?;
    let outcome = if immed {
        let buffer = conn.new_id();
        conn.send(
            Request::new(params, PARAMS_CREATE_IMMED)
                .uint(buffer)
                .int(plane.width as i32)
                .int(plane.height as i32)
                .uint(plane.format)
                .uint(0),
        )?;
        // A refusal can close the socket before the round trip is sent;
        // the error, if one came, is still there to read.
        let synced = match conn.sync(deadline) {
            Err(fail) if fail.is_closed() => conn.wait(deadline, |_| None::<()>)?,
            other => other?,
        };
        match synced {
            Outcome::Got(()) => Outcome::Got(Some(buffer)),
            Outcome::Error { object, code } => Outcome::Error { object, code },
            Outcome::Closed => Outcome::Closed,
            Outcome::TimedOut => Outcome::TimedOut,
        }
    } else {
        conn.send(
            Request::new(params, PARAMS_CREATE)
                .int(plane.width as i32)
                .int(plane.height as i32)
                .uint(plane.format)
                .uint(0),
        )?;
        conn.wait(deadline, |event| {
            match (event.object == params, event.opcode) {
                (true, PARAMS_CREATED) => event.args().uint().map(Some),
                (true, PARAMS_FAILED) => Some(None),
                _ => None,
            }
        })?
    };
    Ok(match outcome {
        Outcome::Got(Some(buffer)) => {
            conn.track_buffer(buffer)?;
            conn.send(Request::new(params, PARAMS_DESTROY))?;
            Import::Buffer(buffer)
        }
        Outcome::Got(None) => {
            conn.send(Request::new(params, PARAMS_DESTROY))?;
            Import::Failed
        }
        Outcome::Error { code, .. } => Import::Error(code),
        Outcome::Closed => Import::Closed,
        Outcome::TimedOut => return Err(Fail::new("an import was never answered")),
    })
}

fn imported(import: Import) -> Res<u32> {
    match import {
        Import::Buffer(buffer) => Ok(buffer),
        Import::Failed => Err(Fail::new("an import of a vgem buffer failed")),
        Import::Error(code) => Err(Fail::with(
            "an import was a protocol error",
            u64::from(code),
        )),
        Import::Closed => Err(Fail::new("an import closed the connection")),
    }
}

/// Attach `buffer` whole with a frame callback and commit; the callback.
fn show(conn: &mut Conn, window: Window, buffer: u32) -> Res<u32> {
    conn.send(
        Request::new(window.surface, SURFACE_ATTACH)
            .uint(buffer)
            .int(0)
            .int(0),
    )?;
    conn.send(
        Request::new(window.surface, SURFACE_DAMAGE)
            .int(0)
            .int(0)
            .int(SIZE as i32)
            .int(SIZE as i32),
    )?;
    let callback = conn.new_id();
    conn.send(Request::new(window.surface, SURFACE_FRAME).uint(callback))?;
    conn.send(Request::new(window.surface, SURFACE_COMMIT))?;
    Ok(callback)
}

/// The compositor's `dmabuf` report for the window named `app_id`, asked
/// through `td-ctl` as the human; each answer's time is kept.
fn report(probe: &Probe<'_>, app_id: &str) -> Res<Option<report::Window>> {
    let asked = Instant::now();
    let output = Command::new("/bin/td-ctl")
        .arg("--socket")
        .arg(probe.control)
        .arg("dmabuf")
        .output()
        .map_err(|e| Fail::io("run td-ctl", &e))?;
    let took = u64::try_from(millis(asked)).unwrap_or(u64::MAX);
    probe.answers.fetch_add(1, Ordering::Relaxed);
    probe.slowest_answer_ms.fetch_max(took, Ordering::Relaxed);
    if !output.status.success() {
        let said = std::str::from_utf8(&output.stderr).unwrap_or("(not UTF-8)");
        say!("td-dmabuf-probe: td-ctl dmabuf said: {}", said.trim_end());
        return Err(Fail::new("td-ctl dmabuf was refused"));
    }
    let text = std::str::from_utf8(&output.stdout)
        .map_err(|_| Fail::new("td-ctl's answer is not UTF-8"))?;
    report::window(text, app_id).map_err(Fail::new)
}

/// Ask the report until `ready` holds for the window named `app_id`,
/// reading the connection meanwhile so pings are answered; ten seconds.
fn await_window(
    probe: &Probe<'_>,
    conn: &mut Conn,
    app_id: &str,
    mut ready: impl FnMut(&report::Window) -> bool,
) -> Res<report::Window> {
    let deadline = secs(10)?;
    loop {
        if let Some(window) = report(probe, app_id)? {
            if ready(&window) {
                return Ok(window);
            }
        }
        if Instant::now() >= deadline {
            return Err(Fail::new(
                "the dmabuf report never showed what was committed",
            ));
        }
        drain(conn, Duration::from_millis(50))?;
    }
}

/// Read and handle what the compositor sent for `pause`.
fn drain(conn: &mut Conn, pause: Duration) -> Res<()> {
    match conn.wait(after(pause)?, |_| None::<()>)? {
        Outcome::TimedOut => Ok(()),
        other => expect_got(other),
    }
}

/// The first window: an import through `create`, its composition, a
/// commit held on an unsignalled fence and applied once it signals, and
/// the replaced buffer's release.
fn composite(probe: &Probe<'_>, conn: &mut Conn, ids: &Ids, window: Window) -> Res<[(Bo, u32); 2]> {
    let app = "td-dmabuf-probe-main";
    let a = bo(probe.card, SIZE, SIZE, PIXEL_A)?;
    let first = imported(import(conn, ids, &Plane::of(&a), false)?)?;
    if first < SERVER_IDS {
        return Err(Fail::with("created named a client id", u64::from(first)));
    }
    say!("TD-DMABUF-IMPORT buffer={first:#x} created=yes");
    let callback = show(conn, window, first)?;
    expect_got(conn.done(callback, secs(10)?)?)?;
    await_window(probe, conn, app, |w| w.dmabuf && w.pixel == Some(PIXEL_A))?;
    say!("TD-DMABUF-COMPOSITED pixel={:06x}", PIXEL_A);

    let b = bo(probe.card, SIZE, SIZE, PIXEL_B)?;
    let second = imported(import(conn, ids, &Plane::of(&b), true)?)?;
    let fence =
        sys::attach_fence(probe.card, b.handle).map_err(|e| Fail::io("attach a fence", &e))?;
    let callback = show(conn, window, second)?;
    expect_got(conn.sync(secs(5)?)?)?;
    await_window(probe, conn, app, |w| w.held == 1)?;
    // Held: half a second on, the commit still waits and A still shows.
    match conn.done(callback, after(Duration::from_millis(500))?)? {
        Outcome::TimedOut => {}
        _ => return Err(Fail::new("a commit on an unsignalled fence was not held")),
    }
    let held = report(probe, app)?.ok_or(Fail::new("the first window left the report"))?;
    if held.held != 1 || held.pixel != Some(PIXEL_A) || conn.releases(first) != 0 {
        return Err(Fail::new("a held commit showed or released something"));
    }
    sys::signal_fence(probe.card, fence).map_err(|e| Fail::io("signal a fence", &e))?;
    expect_got(conn.done(callback, secs(10)?)?)?;
    await_window(probe, conn, app, |w| {
        w.held == 0 && w.pixel == Some(PIXEL_B)
    })?;
    say!(
        "TD-DMABUF-FENCE held=1 pixel-held={:06x} signalled pixel={:06x}",
        PIXEL_A,
        PIXEL_B
    );

    released(conn, first, secs(10)?)?;
    if conn.releases(second) != 0 {
        return Err(Fail::new("the shown buffer was released"));
    }
    say!("TD-DMABUF-RELEASE buffer={first:#x} shown={second:#x} kept=yes");
    Ok([(a, first), (b, second)])
}

/// What a client cannot predict is refused with `failed`, and the client
/// lives on: a memfd, a stride narrower than a row, a pipe and /dev/null,
/// and dimensions past the compositor's limit. The control socket answers
/// and the first window still shows its buffer afterwards.
fn hostile_imports(probe: &Probe<'_>, conn: &mut Conn, ids: &Ids) -> Res<()> {
    let memfd = sys::memfd(u64::from(ROW * SIZE)).map_err(|e| Fail::io("make a memfd", &e))?;
    if import(conn, ids, &plane(&memfd), false)? != Import::Failed {
        return Err(Fail::new("a memfd offered as a dmabuf was not refused"));
    }
    say!("TD-DMABUF-HOSTILE-MEMFD create=failed");
    let narrow = bo(probe.card, SIZE, SIZE, PIXEL_UNSHOWN)?;
    let mut stride = Plane::of(&narrow);
    stride.stride = ROW - 4;
    if import(conn, ids, &stride, false)? != Import::Failed {
        return Err(Fail::new("a stride narrower than a row was not refused"));
    }
    say!("TD-DMABUF-HOSTILE-STRIDE stride={} create=failed", ROW - 4);
    let (reader, _writer) = std::io::pipe().map_err(|e| Fail::io("make a pipe", &e))?;
    let null = File::open("/dev/null").map_err(|e| Fail::io("open /dev/null", &e))?;
    if import(conn, ids, &plane(&reader), false)? != Import::Failed
        || import(conn, ids, &plane(&null), false)? != Import::Failed
    {
        return Err(Fail::new(
            "a pipe or /dev/null offered as a dmabuf was not refused",
        ));
    }
    say!("TD-DMABUF-HOSTILE-FOREIGN pipe=failed null=failed");
    if import(conn, ids, &oversized(&narrow), false)? != Import::Failed {
        return Err(Fail::new("dimensions past the limit were not refused"));
    }
    expect_got(conn.sync(secs(5)?)?)?;
    let shown = report(probe, "td-dmabuf-probe-main")?
        .ok_or(Fail::new("the first window left the report"))?;
    if shown.pixel != Some(PIXEL_B) {
        return Err(Fail::new("a refused import changed what the window shows"));
    }
    say!("TD-DMABUF-HOSTILE-OVERSIZED width={OVERSIZED} create=failed alive=yes ctl=answered");
    Ok(())
}

/// A plane one pixel wider than the compositor's largest surface, one row
/// high, its stride a whole row: refused before its size is measured.
fn oversized(bo: &Bo) -> Plane<'_, OwnedFd> {
    Plane {
        fd: &bo.fd,
        stride: OVERSIZED * 4,
        modifier: MOD_LINEAR,
        width: OVERSIZED,
        height: 1,
        format: XRGB8888,
    }
}

/// A mistake the protocol names ends the client with its error: a buffer
/// smaller than its declared rows, a format and a modifier td never
/// advertised; and what `create` answers `failed`, `create_immed` answers
/// `invalid_wl_buffer`, which ends the client: a memfd, and dimensions
/// past the limit. Each on a connection of its own.
fn hostile_fatal(probe: &Probe<'_>) -> Res<()> {
    let small = bo(probe.card, 16, 16, PIXEL_UNSHOWN)?;
    let mut bounds = Plane::of(&small);
    bounds.stride = ROW;
    fatal(probe, &bounds, false, OUT_OF_BOUNDS)?;
    say!(
        "TD-DMABUF-HOSTILE-BOUNDS declared={SIZE}x{SIZE} buffer=16x16 error=out_of_bounds closed=yes"
    );
    let any = bo(probe.card, SIZE, SIZE, PIXEL_UNSHOWN)?;
    let mut format = Plane::of(&any);
    format.format = NV12;
    fatal(probe, &format, false, INVALID_FORMAT)?;
    let mut modifier = Plane::of(&any);
    modifier.modifier = MOD_INVALID;
    fatal(probe, &modifier, false, INVALID_FORMAT)?;
    say!("TD-DMABUF-HOSTILE-FORMAT nv12=invalid_format modifier=invalid_format closed=yes");
    let memfd = sys::memfd(u64::from(ROW * SIZE)).map_err(|e| Fail::io("make a memfd", &e))?;
    fatal(probe, &plane(&memfd), true, INVALID_WL_BUFFER)?;
    fatal(probe, &oversized(&any), true, INVALID_WL_BUFFER)?;
    say!("TD-DMABUF-HOSTILE-IMMED memfd=invalid_wl_buffer oversized=invalid_wl_buffer closed=yes");
    Ok(())
}

fn fatal<F: AsRawFd>(probe: &Probe<'_>, plane: &Plane<'_, F>, immed: bool, code: u32) -> Res<()> {
    let mut conn = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut conn)?;
    match import(&mut conn, &ids, plane, immed)? {
        Import::Error(got) if got == code => {}
        Import::Error(got) => return Err(Fail::with("the wrong protocol error", u64::from(got))),
        _ => {
            return Err(Fail::with(
                "a protocol mistake was not its error",
                u64::from(code),
            ))
        }
    }
    ended(&mut conn)
}

/// A client the compositor ended: its next round trip finds the socket
/// closed, or the error before the close.
fn ended(conn: &mut Conn) -> Res<()> {
    match conn.sync(secs(5)?) {
        Ok(Outcome::Closed | Outcome::Error { .. }) => Ok(()),
        Err(fail) if fail.is_closed() => Ok(()),
        Err(fail) => Err(fail),
        Ok(_) => Err(Fail::new("an ended client stayed connected")),
    }
}

/// The GPU buffer budget. A client keeps showing 32 MiB buffers, each on a
/// role-less surface of its own and never written, so they cost the guest
/// nothing: the compositor holds what one client may and gives the rest
/// straight back. A 256 MiB buffer on its window, under the hoard, comes
/// back too and leaves the window without a picture. The client lives, a
/// buffer there is room for is then shown, and a client that starts while
/// the hoard stands draws.
fn budget(probe: &Probe<'_>) -> Res<()> {
    let app = "td-dmabuf-probe-budget";
    let mut conn = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut conn)?;
    let window = toplevel(&mut conn, &ids, app)?;
    let mut refused = 0usize;
    for _ in 0..HOARD {
        let surface = conn.new_id();
        conn.send(Request::new(ids.compositor, COMPOSITOR_CREATE_SURFACE).uint(surface))?;
        let (width, height) = HOARD_SIDES;
        let (large, _) = unfilled(probe.card, width, height)?;
        let buffer = imported(import(&mut conn, &ids, &Plane::of(&large), true)?)?;
        show(&mut conn, Window { surface }, buffer)?;
        expect_got(conn.sync(secs(5)?)?)?;
        if conn.releases(buffer) > 0 {
            refused += 1;
        }
    }
    if refused == 0 || refused == HOARD {
        return Err(Fail::with(
            "the compositor held all or none of a hoard of buffers",
            refused as u64,
        ));
    }
    let (huge, bytes) = unfilled(probe.card, HUGE_SIDE, HUGE_SIDE)?;
    let buffer = imported(import(&mut conn, &ids, &Plane::of(&huge), true)?)?;
    show(&mut conn, window, buffer)?;
    released(&mut conn, buffer, secs(5)?)?;
    await_window(probe, &mut conn, app, |w| !w.dmabuf && w.pixel.is_none())?;
    let small = bo(probe.card, SIZE, SIZE, PIXEL_U)?;
    let buffer = imported(import(&mut conn, &ids, &Plane::of(&small), true)?)?;
    show(&mut conn, window, buffer)?;
    await_window(probe, &mut conn, app, |w| w.pixel == Some(PIXEL_U))?;
    let late = "td-dmabuf-probe-late";
    let mut other = Conn::open(probe.wayland, secs(10)?)?;
    let other_ids = Ids::bind(&mut other)?;
    let other_window = toplevel(&mut other, &other_ids, late)?;
    let drawn = bo(probe.card, SIZE, SIZE, PIXEL_P)?;
    let buffer = imported(import(&mut other, &other_ids, &Plane::of(&drawn), true)?)?;
    show(&mut other, other_window, buffer)?;
    await_window(probe, &mut other, late, |w| w.pixel == Some(PIXEL_P))?;
    expect_got(conn.sync(secs(5)?)?)?;
    say!(
        "TD-DMABUF-HOSTILE-BUDGET hoard={HOARD} given-back={refused} huge={bytes} \
         window=plain redrawn=yes late-client=drew alive=yes"
    );
    Ok(())
}

/// A fence that never signals: each commit holds, passes the 3 s bound and
/// applies without its buffer, the previous contents staying; the third
/// such expiry in a row ends the client.
fn unsignalled(probe: &Probe<'_>) -> Res<()> {
    let app = "td-dmabuf-probe-unsignalled";
    let mut conn = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut conn)?;
    let window = toplevel(&mut conn, &ids, app)?;
    let shown = bo(probe.card, SIZE, SIZE, PIXEL_U)?;
    let first = imported(import(&mut conn, &ids, &Plane::of(&shown), true)?)?;
    let callback = show(&mut conn, window, first)?;
    expect_got(conn.done(callback, secs(10)?)?)?;
    await_window(probe, &mut conn, app, |w| w.pixel == Some(PIXEL_U))?;
    let mut expired = [0u128; 2];
    let mut fences = [0u32; 3];
    let mut bos = [None, None, None];
    for round in 0..3u32 {
        let next = bo(probe.card, SIZE, SIZE, PIXEL_UNSHOWN)?;
        let buffer = imported(import(&mut conn, &ids, &Plane::of(&next), true)?)?;
        let fence = sys::attach_fence(probe.card, next.handle)
            .map_err(|e| Fail::io("attach a fence", &e))?;
        if let Some(slot) = fences.get_mut(round as usize) {
            *slot = fence;
        }
        let committed = Instant::now();
        show(&mut conn, window, buffer)?;
        if round == 2 {
            let deadline = after(Duration::from_millis(EXPIRY_LATEST_MS as u64 + 3000))?;
            loop {
                match conn.wait(deadline, |_| None::<()>)? {
                    Outcome::Closed => break,
                    Outcome::TimedOut => {
                        return Err(Fail::new("a third expiry in a row did not end the client"))
                    }
                    Outcome::Error { .. } | Outcome::Got(()) => {}
                }
            }
            let ended = millis(committed);
            for fence in fences {
                let _ = sys::signal_fence(probe.card, fence);
            }
            if ended < EXPIRY_EARLIEST_MS {
                return Err(Fail::with(
                    "a client was ended before its third fence's bound",
                    ended as u64,
                ));
            }
            say!(
                "TD-DMABUF-HOSTILE-UNSIGNALLED bound-ms={FENCE_BOUND_MS} expiry-ms={},{} pixel={:06x} expiries=1,2 disconnected-ms={ended}",
                expired[0], expired[1], PIXEL_U
            );
            drop(bos);
            return Ok(());
        }
        await_window(probe, &mut conn, app, |w| w.held == 1)?;
        let after_expiry = await_window(probe, &mut conn, app, |w| w.expiries > round)?;
        let took = millis(committed);
        if !(EXPIRY_EARLIEST_MS..=EXPIRY_LATEST_MS).contains(&took) {
            return Err(Fail::with("a fence expired outside its bound", took as u64));
        }
        if after_expiry.expiries != round + 1 || after_expiry.pixel != Some(PIXEL_U) {
            return Err(Fail::new("an expired fence changed what the window shows"));
        }
        if let Some(slot) = expired.get_mut(round as usize) {
            *slot = took;
        }
        released(&mut conn, buffer, secs(10)?)?;
        if let Some(slot) = bos.get_mut(round as usize) {
            *slot = Some(next);
        }
    }
    Err(Fail::new("the unsignalled rounds ran out"))
}

/// A client that renders into a buffer again after committing it: a
/// role-less surface's committed buffer gains an unsignalled write fence,
/// then a new subsurface shows it, which asks a copy no commit fenced. The
/// copy helper's sync waits on the fence, the 1 s copy bound kills it, and
/// three such failures in a row end the client.
fn rewrite(probe: &Probe<'_>) -> Res<()> {
    let app = "td-dmabuf-probe-rewrite";
    let mut conn = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut conn)?;
    let parent = toplevel(&mut conn, &ids, app)?;
    let shown = bo(probe.card, SIZE, SIZE, PIXEL_P)?;
    let first = imported(import(&mut conn, &ids, &Plane::of(&shown), true)?)?;
    let callback = show(&mut conn, parent, first)?;
    expect_got(conn.done(callback, secs(10)?)?)?;
    await_window(probe, &mut conn, app, |w| w.pixel == Some(PIXEL_P))?;
    let child = conn.new_id();
    conn.send(Request::new(ids.compositor, COMPOSITOR_CREATE_SURFACE).uint(child))?;
    let drawn = bo(probe.card, SIZE, SIZE, PIXEL_UNSHOWN)?;
    let buffer = imported(import(&mut conn, &ids, &Plane::of(&drawn), true)?)?;
    let child_window = Window { surface: child };
    show(&mut conn, child_window, buffer)?;
    expect_got(conn.sync(secs(5)?)?)?;
    let fence =
        sys::attach_fence(probe.card, drawn.handle).map_err(|e| Fail::io("attach a fence", &e))?;
    let started = Instant::now();
    let subsurface = conn.new_id();
    conn.send(
        Request::new(ids.subcompositor, SUBCOMPOSITOR_GET_SUBSURFACE)
            .uint(subsurface)
            .uint(child)
            .uint(parent.surface),
    )?;
    conn.send(Request::new(parent.surface, SURFACE_COMMIT))?;
    let deadline = after(Duration::from_millis(REWRITE_LATEST_MS as u64))?;
    loop {
        // The control socket answers while the helper is stuck.
        report(probe, app)?;
        match conn.wait(after(Duration::from_millis(200))?, |_| None::<()>)? {
            Outcome::Closed => break,
            Outcome::TimedOut if Instant::now() >= deadline => {
                return Err(Fail::new("a client whose copies stall was never ended"))
            }
            _ => {}
        }
    }
    let ended = millis(started);
    let _ = sys::signal_fence(probe.card, fence);
    if ended < REWRITE_EARLIEST_MS {
        return Err(Fail::with(
            "a stalled client ended before three copy bounds",
            ended as u64,
        ));
    }
    say!("TD-DMABUF-HOSTILE-REWRITE copy-bound-ms=1000 failures=3 disconnected-ms={ended}");
    Ok(())
}

/// A client that commits far faster than its fence: at most two of its
/// commits are held, it is not ended for it, and every commit applies once
/// the fence signals, each frame callback answered. Then the object bound:
/// a client reaches exactly `MAX_OBJECTS` and is ended at the next.
fn flood(probe: &Probe<'_>) -> Res<()> {
    let app = "td-dmabuf-probe-flood";
    let mut conn = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut conn)?;
    let window = toplevel(&mut conn, &ids, app)?;
    let base = bo(probe.card, SIZE, SIZE, PIXEL_F0)?;
    let first = imported(import(&mut conn, &ids, &Plane::of(&base), true)?)?;
    let callback = show(&mut conn, window, first)?;
    expect_got(conn.done(callback, secs(10)?)?)?;
    await_window(probe, &mut conn, app, |w| w.pixel == Some(PIXEL_F0))?;
    let fenced = bo(probe.card, SIZE, SIZE, PIXEL_F1)?;
    let buffer = imported(import(&mut conn, &ids, &Plane::of(&fenced), true)?)?;
    let fence =
        sys::attach_fence(probe.card, fenced.handle).map_err(|e| Fail::io("attach a fence", &e))?;
    // Each commit allocates only its callback's id, so they run on.
    let mut callbacks = (0, 0);
    for commit in 0..FLOOD_COMMITS {
        let callback = show(&mut conn, window, buffer)?;
        if commit == 0 {
            callbacks.0 = callback;
        }
        callbacks.1 = callback;
    }
    if callbacks.1.checked_sub(callbacks.0) != Some(FLOOD_COMMITS - 1) {
        return Err(Fail::new("the flood's callbacks do not run on"));
    }
    expect_got(conn.sync(secs(5)?)?)?;
    let mut most = 0;
    let mut answered = 0u32;
    let sampled = secs(1)?;
    while Instant::now() < sampled {
        let window = report(probe, app)?.ok_or(Fail::new("the flooding window left the report"))?;
        most = most.max(window.held);
        if window.held > 2 {
            return Err(Fail::with(
                "more than two commits were held",
                u64::from(window.held),
            ));
        }
        // Held, so none is answered yet.
        match conn.wait(after(Duration::from_millis(50))?, |event| {
            (event.opcode == CALLBACK_DONE && (callbacks.0..=callbacks.1).contains(&event.object))
                .then_some(())
        })? {
            Outcome::TimedOut => {}
            Outcome::Got(()) => answered += 1,
            other => expect_got(other)?,
        }
    }
    if most != 2 || answered != 0 {
        return Err(Fail::with(
            "the flood did not fill the queue, or a held frame was answered",
            u64::from(most),
        ));
    }
    sys::signal_fence(probe.card, fence).map_err(|e| Fail::io("signal a fence", &e))?;
    let deadline = secs(10)?;
    let mut seen = [false; FLOOD_COMMITS as usize];
    while seen.iter().any(|done| !done) {
        let done = conn.wait(deadline, |event| {
            (event.opcode == CALLBACK_DONE)
                .then(|| event.object.checked_sub(callbacks.0))
                .flatten()
                .filter(|index| *index < FLOOD_COMMITS)
        })?;
        match done {
            Outcome::Got(index) => match seen.get_mut(index as usize) {
                Some(slot) if !*slot => *slot = true,
                _ => return Err(Fail::new("a frame callback was answered twice")),
            },
            Outcome::TimedOut => {
                return Err(Fail::with(
                    "the flood's frame callbacks were not all answered",
                    seen.iter().filter(|done| **done).count() as u64,
                ))
            }
            Outcome::Error { code, .. } => {
                return Err(Fail::with("a protocol error", u64::from(code)))
            }
            Outcome::Closed => return Err(Fail::new("the flooding client was ended")),
        }
    }
    await_window(probe, &mut conn, app, |w| {
        w.held == 0 && w.pixel == Some(PIXEL_F1)
    })?;
    expect_got(conn.sync(secs(5)?)?)?;

    // The bound: the display, the registry and four globals are six
    // objects; params fill all but one place, and the round trip's callback
    // takes the last, which is admitted. One more params fills it, and the
    // next round trip's callback ends the client.
    let mut objects = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut objects)?;
    let room = MAX_OBJECTS - BOUND_OBJECTS - 1;
    for _ in 0..room {
        let params = objects.new_id();
        objects.send(Request::new(ids.dmabuf, DMABUF_CREATE_PARAMS).uint(params))?;
    }
    expect_got(objects.sync(secs(5)?)?)?;
    let params = objects.new_id();
    objects.send(Request::new(ids.dmabuf, DMABUF_CREATE_PARAMS).uint(params))?;
    ended(&mut objects)?;
    say!(
        "TD-DMABUF-HOSTILE-FLOOD commits={FLOOD_COMMITS} held-max={most} frames-answered={FLOOD_COMMITS} objects-held={MAX_OBJECTS} ended-at={}",
        MAX_OBJECTS + 1
    );
    Ok(())
}

/// The well-behaved client: one window committing frame after frame, each
/// waiting for the last's callback, until told to stop. Every frame's wait
/// is bounded; the longest is kept.
fn witness(probe: &Probe<'_>, stop: &AtomicBool, frames: &AtomicU64, gap: &AtomicU64) -> Res<()> {
    let mut conn = Conn::open(probe.wayland, secs(10)?)?;
    let ids = Ids::bind(&mut conn)?;
    let window = toplevel(&mut conn, &ids, "td-dmabuf-probe-witness")?;
    let drawn = bo(probe.card, SIZE, SIZE, PIXEL_W)?;
    let buffer = imported(import(&mut conn, &ids, &Plane::of(&drawn), true)?)?;
    let mut last = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        let callback = show(&mut conn, window, buffer)?;
        match conn.done(callback, after(Duration::from_millis(RESPONSIVE_MS * 2))?)? {
            Outcome::Got(()) => {}
            _ => return Err(Fail::new("the well-behaved client's frame never came")),
        }
        let waited = u64::try_from(millis(last)).unwrap_or(u64::MAX);
        gap.fetch_max(waited, Ordering::Relaxed);
        frames.fetch_add(1, Ordering::Relaxed);
        last = Instant::now();
    }
    Ok(())
}
