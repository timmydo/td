//! Run the installed viewer and its SSH observations in a private KVM peer.
mod clipboard;
use std::fs::{self, File, Permissions};
use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use td_alloc as allocation;

type Result<T> = std::result::Result<T, String>;
const WAIT: Duration = Duration::from_secs(40);
const LAYOUT: &str = "/bin/td-ctl --socket /run/td-compositor/1000/td-control layout";

fn error(e: impl std::fmt::Display) -> String {
    allocation::format(format_args!("{e}")).unwrap_or_default()
}

fn no_storage<T>(_: T) -> String {
    String::new()
}

fn child(parent: &Path, name: &str) -> Result<PathBuf> {
    let mut bytes = allocation::copy(parent.as_os_str().as_bytes()).map_err(no_storage)?;
    if !bytes.ends_with(b"/") && !name.is_empty() {
        allocation::push(&mut bytes, b'/').map_err(no_storage)?;
    }
    allocation::extend_from_slice(&mut bytes, name.as_bytes()).map_err(no_storage)?;
    Ok(std::ffi::OsString::from_vec(bytes).into())
}

fn read_bytes(mut input: impl Read, limit: usize) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        let n = input.read(&mut chunk).map_err(error)?;
        if n == 0 {
            return Ok(bytes);
        }
        if n > limit.saturating_sub(bytes.len()) {
            return Err(error("desktop oracle input exceeds bound"));
        }
        allocation::extend_from_slice(&mut bytes, chunk.get(..n).ok_or("invalid read count")?)
            .map_err(no_storage)?;
    }
}

fn text_file(path: &Path, limit: usize) -> Result<String> {
    String::from_utf8(read_bytes(File::open(path).map_err(error)?, limit)?).map_err(error)
}

struct Process(Child);
impl Process {
    fn start(command: &mut Command) -> Result<Self> {
        command.spawn().map(Self).map_err(error)
    }
    fn alive(&mut self) -> Result<()> {
        if let Some(status) = self.0.try_wait().map_err(error)? {
            return Err(error(format_args!(
                "desktop fixture process exited: {status}"
            )));
        }
        Ok(())
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait<T>(what: &str, mut poll: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let end = Instant::now() + WAIT;
    loop {
        if let Some(value) = poll()? {
            return Ok(value);
        }
        if Instant::now() >= end {
            return Err(error(format_args!("timed out waiting for {what}")));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

struct Login<'a> {
    work: &'a Path,
    ssh: String,
}
impl<'a> Login<'a> {
    fn prepare(work: &'a Path) -> Result<Self> {
        let host = text_file(&child(work, "host.pub")?, 4096)?;
        fs::write(
            child(work, "known")?,
            allocation::format(format_args!("desktop-oracle {host}")).map_err(no_storage)?,
        )
        .map_err(error)?;
        // Relative key paths are resolved in the private working directory
        // of both SSH clients. An absolute config path is passed with -F.
        let config = allocation::format(format_args!(
            "Host desktop-oracle\n HostName 192.0.2.2\n Port 22\n User tester\n \
             IdentityFile key\n IdentityAgent none\n IdentitiesOnly yes\n \
             HostKeyAlias desktop-oracle\n UserKnownHostsFile known\n GlobalKnownHostsFile /dev/null\n \
             StrictHostKeyChecking yes\n BatchMode yes\n ConnectTimeout 3\n \
             ServerAliveInterval 3\n ServerAliveCountMax 2\n"
        )).map_err(no_storage)?;
        fs::write(child(work, "config")?, config).map_err(error)?;
        let bin = child(work, "bin")?;
        fs::create_dir(&bin).map_err(error)?;
        let wrapper = child(&bin, "ssh")?;
        fs::write(
            &wrapper,
            b"#!/bin/sh\nexec \"$TD_ORACLE_SSH\" -F \"$TD_ORACLE_CONFIG\" \"$@\"\n",
        )
        .and_then(|()| fs::set_permissions(&wrapper, Permissions::from_mode(0o700)))
        .map_err(error)?;
        Ok(Self {
            work,
            ssh: allocation::string("/bin/ssh").map_err(no_storage)?,
        })
    }

    fn read(&self, command: &str) -> Result<Option<String>> {
        let file = child(self.work, "observation")?;
        let mut child = Process::start(
            Command::new(&self.ssh)
                .current_dir(self.work)
                .args(["-F", "config", "desktop-oracle", command])
                .stdin(Stdio::null())
                .stderr(Stdio::null())
                .stdout(File::create(&file).map_err(error)?),
        )?;
        let status = wait("SSH observation", || child.0.try_wait().map_err(error))?;
        if !status.success() {
            return Ok(None);
        }
        let contents = text_file(&file, 256 * 1024)?;
        Ok(Some(contents))
    }
}

struct Viewer {
    process: Process,
    compositor: Process,
    control: PathBuf,
    session: String,
    serial: u64,
}
impl Viewer {
    fn start(login: &Login, compositor: &Path, viewer: &Path) -> Result<Self> {
        let work = login.work;
        let ready = child(work, "headless.log")?;
        let mut comp = Process::start(
            Command::new(compositor)
                .current_dir(work)
                .args([
                    "headless",
                    "--session-dir",
                    "/proc/self/cwd/v",
                    "--width",
                    "800",
                    "--height",
                    "600",
                    "--input-control",
                    "enabled",
                    "--capture-control",
                    "enabled",
                ])
                .stdin(Stdio::piped())
                .stdout(File::create(&ready).map_err(error)?),
        )?;
        let session = wait("host compositor", || {
            comp.alive()?;
            let log = text_file(&ready, 64 * 1024)?;
            log.lines()
                .filter(|line| line.starts_with("TD-COMPOSITOR-HEADLESS-READY "))
                .flat_map(str::split_ascii_whitespace)
                .find_map(|f| f.strip_prefix("session="))
                .map(allocation::string)
                .transpose()
                .map_err(no_storage)
        })?;
        Ok(Self {
            process: Self::connect(login, viewer)?,
            compositor: comp,
            control: child(work, "v/td-control")?,
            session,
            serial: 0,
        })
    }

    fn connect(login: &Login, viewer: &Path) -> Result<Process> {
        let work = login.work;
        let path = child(work, "bin")?;
        Process::start(
            Command::new(viewer)
                .current_dir(work)
                .arg("desktop-oracle")
                .env("PATH", path)
                .env("TD_ORACLE_SSH", &login.ssh)
                .env("TD_ORACLE_CONFIG", child(work, "config")?)
                .env_remove("WAYLAND_SOCKET")
                .env("WAYLAND_DISPLAY", "/proc/self/cwd/v/wayland-0")
                .env("XDG_RUNTIME_DIR", work)
                .stdin(Stdio::null()),
        )
    }

    fn request(&mut self, command: &str) -> Result<Vec<u8>> {
        self.compositor.alive()?;
        let mut socket = UnixStream::connect(&self.control).map_err(error)?;
        socket.set_read_timeout(Some(WAIT)).map_err(error)?;
        socket.set_write_timeout(Some(WAIT)).map_err(error)?;
        writeln!(socket, "{command}").map_err(error)?;
        let reply = read_bytes(socket, 2_000_000)?;
        if !reply.starts_with(b"ok\n") {
            return Err(error(format_args!("local compositor refused {command}")));
        }
        Ok(reply)
    }
    fn key(&mut self, code: u16, down: bool) -> Result<()> {
        self.serial += 1;
        let direction = if down { "down" } else { "up" };
        self.request(
            &allocation::format(format_args!(
                "key {} {} {code} {direction}",
                self.session, self.serial
            ))
            .map_err(no_storage)?,
        )
        .map(|_| ())
    }
    fn pointer(&mut self, x: usize, y: usize, held: bool) -> Result<()> {
        self.serial += 1;
        self.request(
            &allocation::format(format_args!(
                "pointer {} {} {x} {y} {} 0 0",
                self.session,
                self.serial,
                u8::from(held)
            ))
            .map_err(no_storage)?,
        )
        .map(|_| ())
    }

    fn ctrl(&mut self, code: u16) -> Result<()> {
        self.key(29, true)?;
        self.tap(code)?;
        self.key(29, false)
    }

    fn focused(&mut self, app: &str) -> Result<()> {
        wait(app, || {
            self.process.alive()?;
            let layout = String::from_utf8(self.request("layout")?).map_err(error)?;
            Ok(layout
                .lines()
                .any(|line| {
                    line.split_ascii_whitespace()
                        .any(|s| s.strip_prefix("app_id=") == Some(app))
                        && line.contains("focused=true")
                })
                .then_some(()))
        })
    }

    fn tap(&mut self, code: u16) -> Result<()> {
        self.key(code, true)?;
        self.key(code, false)
    }
    fn text(&mut self, text: &str) -> Result<()> {
        for byte in text.bytes() {
            let code = [
                (16, "qwertyuiop"),
                (30, "asdfghjkl"),
                (44, "zxcvbnm"),
                (53, "/"),
            ]
            .into_iter()
            .find_map(|(first, row)| {
                row.bytes()
                    .position(|key| key == byte)
                    .and_then(|offset| u16::try_from(offset).ok())
                    .map(|offset| first + offset)
            })
            .ok_or("unsupported fixture key")?;
            self.tap(code)?;
        }
        Ok(())
    }
    fn capture(&mut self) -> Result<Vec<u8>> {
        let mut reply = self.request("capture")?;
        let start = reply
            .len()
            .checked_sub(800 * 600 * 3)
            .ok_or("short viewer capture")?;
        reply.drain(..start);
        Ok(reply)
    }
}

// Ignore the host compositor's bars and the guest's window title. A
// blinking caret changes only a few columns, a word changes many.
fn changed_columns(before: &[u8], after: &[u8]) -> usize {
    (8..792)
        .filter(|x| {
            (75..510).any(|y| {
                let i = 3 * (800 * y + x);
                before.get(i..i + 3) != after.get(i..i + 3)
            })
        })
        .count()
}

struct ViewerWindow {
    size: (u16, u16),
    origin: (u16, u16),
}

fn layout_pair(line: &str, first: &str, second: &str) -> Option<(u16, u16)> {
    let field = |name: &str| {
        line.split_ascii_whitespace()
            .find_map(|s| s.strip_prefix(name))?
            .parse()
            .ok()
    };
    Some((field(first)?, field(second)?))
}

// The host window and the guest compositor report their own geometry.
fn matched_window(view: &mut Viewer, login: &Login) -> Result<ViewerWindow> {
    wait("guest desktop matches the viewer window", || {
        let layout = String::from_utf8(view.request("layout")?).map_err(error)?;
        let window = layout
            .lines()
            .find(|line| line.contains("app_id=td-desktop "))
            .and_then(|line| {
                Some(ViewerWindow {
                    size: layout_pair(line, "width=", "height=")?,
                    origin: layout_pair(line, "x=", "y=")?,
                })
            });
        let guest = login.read(LAYOUT)?;
        let remote = guest
            .as_deref()
            .and_then(|s| s.lines().next())
            .and_then(|line| layout_pair(line, "width=", "height="));
        Ok(window.filter(|w| Some(w.size) == remote))
    })
}

struct Physical;
impl Physical {
    fn request(&self, action: &str) -> Result<()> {
        println!("TD-VIEWER-PHYSICAL {action}");
        let mut ack = [0; 3];
        std::io::stdin().read_exact(&mut ack).map_err(error)?;
        if &ack != b"OK\n" {
            return Err(error("physical observation acknowledgement"));
        }
        Ok(())
    }
}
fn lock(guest: &mut Physical, _work: &Path) -> Result<()> {
    guest.request("lock")
}

fn run() -> Result<()> {
    let work = Path::new("/work");
    std::env::set_current_dir(work).map_err(error)?;
    let login = Login::prepare(work)?;
    let host_editor = Path::new("/bin/td-editor");
    let viewer = Path::new("/bin/td-desktop");
    let compositor = Path::new("/bin/td-compositor");
    let mut guest = Physical;
    lock(&mut guest, work)?;
    let mut view = Viewer::start(&login, compositor, viewer)?;
    // The empty ordinary scene has a BGRX ground of 30 25 20; sample
    // the viewer's RGB capture before sending the first shortcut.
    wait(
        "focused viewer with its first ordinary desktop frame",
        || {
            let layout = String::from_utf8(view.request("layout")?).map_err(error)?;
            if !layout
                .lines()
                .any(|line| line.contains("app_id=td-desktop") && line.contains("focused=true"))
            {
                return Ok(None);
            }
            let pixels = view.capture()?;
            let center = 3 * (300 * 800 + 400);
            Ok((pixels.get(center..center + 3) == Some(&[0x20, 0x25, 0x30])).then_some(()))
        },
    )?;
    let initial_size = matched_window(&mut view, &login)?.size;
    view.request("fullscreen")?;
    let fullscreen_size = matched_window(&mut view, &login)?.size;
    if fullscreen_size == initial_size {
        return Err(error("viewer fullscreen did not resize the workspace"));
    }
    view.request("fullscreen")?;
    let (left, top) = matched_window(&mut view, &login)?.origin;
    view.tap(66)?;
    view.tap(10)?;
    wait("empty workspace nine", || {
        Ok(login.read(LAYOUT)?.filter(|s| {
            s.contains("workspace active=9 ")
                && !s
                    .lines()
                    .any(|l| l.starts_with("window ") && l.contains("workspace=9 "))
        }))
    })?;
    let empty = view.capture()?;
    let (x, y) = (usize::from(left) + 12, usize::from(top) + 12);
    view.pointer(x, y, false)?;
    view.pointer(x, y, true)?;
    view.pointer(x, y, false)?;
    view.text("editor")?;
    view.tap(28)?;
    wait("focused editor", || {
        Ok(login.read(LAYOUT)?.filter(|s| {
            s.lines()
                .any(|l| l.contains("app_id=td-editor") && l.contains("focused=true"))
        }))
    })?;
    lock(&mut guest, work)?;
    let editor = wait("editor shown in viewer", || {
        let pixels = view.capture()?;
        Ok((changed_columns(&empty, &pixels) > 200).then_some(pixels))
    })?;
    guest.request("x")?;
    view.text("tdedit")?;
    wait("typed word rendered in viewer", || {
        Ok((changed_columns(&editor, &view.capture()?) >= 12).then_some(()))
    })?;
    view.ctrl(31)?; // Save As
    view.ctrl(22)?; // Clear the path field.
    view.text("/var/home/tester/viewer")?;
    view.tap(28)?;
    wait("remote-only text saved by the editor", || {
        Ok(login
            .read("cat \"$HOME/viewer\"")?
            .filter(|s| s == "tdedit"))
    })?;
    lock(&mut guest, work)?;
    clipboard::exercise(&mut view, &login, viewer, host_editor, &mut guest)?;
    guest.request("attention")?;
    wait("viewer paused for physical secure attention", || {
        Ok(String::from_utf8(view.request("layout")?)
            .map_err(error)?
            .contains("desktop unavailable")
            .then_some(()))
    })?;
    let blank = wait("withheld viewer pixels", || {
        let pixels = view.capture()?;
        let center = 3 * (300 * 800 + 400);
        Ok((pixels.get(center..center + 3) == Some(&[0, 0, 0])).then_some(pixels))
    })?;
    guest.request("esc")?;
    wait("ordinary viewer pixels resumed", || {
        Ok((changed_columns(&blank, &view.capture()?) > 200).then_some(()))
    })?;
    lock(&mut guest, work)?;
    drop(view);
    lock(&mut guest, work)?;

    Ok(())
}

fn main() -> std::process::ExitCode {
    match run() {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("td-desktop-peer: {e}");
            std::process::ExitCode::FAILURE
        }
    }
}
