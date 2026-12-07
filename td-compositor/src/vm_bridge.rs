//! The VM carrier terminates inside the compositor, outside public Wayland.
use crate::{conn, runtime::Runtime, server::TransferEndpoint, vm_wire as wire};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// One transfer of a selection this compositor owns: the destination's
/// endpoint and the bytes to write there.
pub(crate) struct ClipboardWrite {
    pub file: File,
    pub bytes: Arc<Vec<u8>>,
}

/// The one writer for every compositor-owned selection, the VM bridge's
/// imported text and Print's picture alike: two transfers queued, each
/// under `write_clipboard`'s bound, so a stalled destination costs only
/// its own transfer and the next. Here because this module holds the one
/// bounded transport entry outside the Wayland connection; it starts
/// whether or not a bridge is assigned.
pub(crate) fn start_clipboard_writer() -> Result<mpsc::SyncSender<ClipboardWrite>, String> {
    let (sender, receiver) = mpsc::sync_channel::<ClipboardWrite>(2);
    thread::Builder::new()
        .name("td-clipboard".into())
        .spawn(move || {
            while let Ok(mut write) = receiver.recv() {
                // Payloads and endpoint diagnostics never enter the log.
                if conn::write_clipboard(&mut write.file, &write.bytes).is_err() {
                    eprintln!("td-compositor: clipboard destination closed or timed out");
                }
            }
        })
        .map_err(|e| format!("start clipboard writer: {e}"))?;
    Ok(sender)
}

pub(crate) fn start(
    runtime: Arc<Mutex<Runtime>>,
    task_launcher: Option<crate::authority::Launcher>,
) -> Result<(), String> {
    let record = Path::new("/run/td-compositor/1000/vm-port");
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(record)
    {
        Ok(value) => value,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("open VM port assignment: {e}")),
    };
    let metadata = file.metadata().map_err(|e| e.to_string())?;
    let uid = fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid();
    if !metadata.is_file() || metadata.uid() != uid || metadata.mode() & 0o077 != 0 {
        return Err("VM port assignment is not a private compositor file".into());
    }
    let mut path = String::new();
    file.take(129)
        .read_to_string(&mut path)
        .map_err(|e| e.to_string())?;
    if path.len() > 128
        || !path.strip_prefix("/dev/vport").is_some_and(|suffix| {
            suffix.split_once('p').is_some_and(|(a, b)| {
                !a.is_empty()
                    && !b.is_empty()
                    && a.bytes().chain(b.bytes()).all(|b| b.is_ascii_digit())
            })
        })
    {
        return Err("invalid assigned VM port path".into());
    }
    // Refuse final symlinks and validate the opened object before any I/O.
    let port = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(0x20000 | 0x800)
        .open(path)
        .map_err(|e| format!("open assigned VM port: {e}"))?;
    let meta = port
        .metadata()
        .map_err(|e| format!("inspect VM port: {e}"))?;
    if !meta.file_type().is_char_device() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err("VM port is not a private compositor character device".into());
    }
    thread::Builder::new()
        .name("td-vm-bridge".into())
        .spawn(move || serve(port, runtime, task_launcher))
        .map_err(|error| format!("start VM bridge: {error}"))?;
    eprintln!("td-compositor: td VM bridge v1 available");
    Ok(())
}

struct Session {
    admission: crate::allocation::Alloc,
    lease: Option<(u64, u64, Instant)>,
}

impl Session {
    fn new(admission: crate::allocation::Alloc) -> Self {
        Self {
            admission,
            lease: None,
        }
    }

    fn handle(
        &mut self,
        request: wire::Message,
        runtime: &Arc<Mutex<Runtime>>,
        feed_path: &Path,
        task_launch: &mut impl FnMut(crate::authority::Program) -> Result<(), String>,
    ) -> wire::Message {
        let id = request.id;
        let result = self.dispatch(request, runtime, feed_path, task_launch);
        match result {
            Ok((revision, data)) => wire::Message::new(id, wire::OK, revision, data),
            Err(error) => wire::Message::new(id, wire::ERROR, 0, error.into_bytes()),
        }
    }

    fn dispatch(
        &mut self,
        request: wire::Message,
        runtime: &Arc<Mutex<Runtime>>,
        feed_path: &Path,
        task_launch: &mut impl FnMut(crate::authority::Program) -> Result<(), String>,
    ) -> Result<(u64, Vec<u8>), String> {
        match request.verb.as_str() {
            wire::SNAPSHOT if request.data.is_empty() && request.revision == 0 => {
                self.lease = None;
                let revision = runtime
                    .lock()
                    .map_err(|_| "runtime lock poisoned")?
                    .vm_snapshot()?;
                self.lease = Some((request.id, revision, Instant::now() + wire::TIMEOUT));
                Ok((revision, b"clipboard-v1 feed-v1".to_vec()))
            }
            wire::PUT | wire::GET => {
                let (id, revision, deadline) = self
                    .lease
                    .take()
                    .ok_or("clipboard action needs a fresh snapshot")?;
                if id != request.id || revision != request.revision || Instant::now() >= deadline {
                    return Err("clipboard snapshot expired or mismatched".into());
                }
                if request.verb == wire::PUT {
                    runtime
                        .lock()
                        .map_err(|_| "runtime lock poisoned")?
                        .vm_put(revision, request.data)?;
                    Ok((revision, Vec::new()))
                } else {
                    if !request.data.is_empty() {
                        return Err("get has no payload".into());
                    }
                    Ok((
                        revision,
                        read_selection(&self.admission, runtime, revision, deadline)?,
                    ))
                }
            }
            wire::KEY if request.revision == 0 => {
                self.lease = None;
                let uid = fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid();
                guest_key(
                    &feed_path.with_file_name("vm-git-identity"),
                    Path::new(wire::git_key::RESPONSE),
                    &request.data,
                    uid,
                    1000,
                )
                .map(|data| (0, data))
            }
            wire::WORKSPACE | wire::WORKSPACE_ENSURE if request.revision == 0 => {
                self.lease = None;
                let uid = fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid();
                guest_workspace(
                    &feed_path.with_file_name("vm-workspace"),
                    Path::new(wire::workspace::RESPONSE),
                    &request.data,
                    uid,
                    1000,
                    request.verb == wire::WORKSPACE_ENSURE,
                )
                .map(|data| (0, data))
            }
            wire::WORKSPACE_TERMINAL if request.revision == 0 => {
                self.lease = None;
                let plan = wire::workspace::Plan::parse(&request.data)?;
                let uid = fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid();
                let ready = ready_workspace(
                    &feed_path.with_file_name("vm-workspace"),
                    Path::new(wire::workspace::RESPONSE),
                    &request.data,
                    &plan,
                    uid,
                    1000,
                )?;
                launch_task_terminal(&ready, &plan, &request.verb, task_launch)?;
                Ok((0, wire::TASK_TERMINAL_QUEUED.to_vec()))
            }
            wire::POWEROFF if request.revision == 0 && request.data.is_empty() => {
                self.lease = None;
                publish_request(
                    &feed_path.with_file_name("vm-poweroff"),
                    wire::POWER_RECORD,
                    false,
                )?;
                Ok((0, wire::POWER_QUEUED.to_vec()))
            }
            wire::FEED if request.revision == 0 => {
                self.lease = None;
                publish_feed(feed_path, &request.data)?;
                Ok((0, Vec::new()))
            }
            _ => Err("invalid host request".into()),
        }
    }
}

fn launch_task_terminal(
    status: &[u8],
    plan: &wire::workspace::Plan,
    verb: &str,
    task_launch: &mut impl FnMut(crate::authority::Program) -> Result<(), String>,
) -> Result<(), String> {
    wire::workspace::parse_ready(status, plan)?;
    let terminal = match verb {
        wire::WORKSPACE_TERMINAL => crate::authority::Program::Task,
        _ => return Err("invalid task launch selection".into()),
    };
    task_launch(terminal)
}

fn serve(
    mut port: File,
    runtime: Arc<Mutex<Runtime>>,
    task_launcher: Option<crate::authority::Launcher>,
) {
    let mut decoder = wire::Decoder::default();
    let mut session = Session::new(crate::allocation::Alloc::UNLIMITED);
    let mut buffer = [0; 4096];
    let mut idle = 0u8;
    loop {
        match port.read(&mut buffer) {
            Ok(0) => {
                session.lease = None;
                decoder = wire::Decoder::default();
                idle = idle.saturating_add(1);
                thread::sleep(Duration::from_millis(if idle < 5 { 20 } else { 100 }));
            }
            Ok(n) => {
                idle = 0;
                let Some(bytes) = buffer.get(..n) else {
                    session.lease = None;
                    continue;
                };
                for byte in bytes {
                    if let Some(result) = decoder.push(*byte, Instant::now()) {
                        let Ok(request) = result else {
                            session.lease = None;
                            continue;
                        };
                        let mut task_launch = |terminal| {
                            task_launcher
                                .as_ref()
                                .ok_or_else(|| {
                                    "task launch requires the paired authority".to_string()
                                })?
                                .launch_selected(terminal)
                        };
                        let response = session.handle(
                            request,
                            &runtime,
                            Path::new(wire::FEED_FILE),
                            &mut task_launch,
                        );
                        let Ok(bytes) = response.encode() else {
                            session.lease = None;
                            continue;
                        };
                        if wire::write_all(&mut port, &bytes, Instant::now() + wire::TIMEOUT)
                            .is_err()
                        {
                            session.lease = None;
                        }
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                idle = idle.saturating_add(1);
                thread::sleep(Duration::from_millis(if idle < 5 { 5 } else { 100 }))
            }
            Err(_) => {
                // Hot-unplug is not reassignment. A later deployment restart
                // must obtain a fresh seatd-checked device.
                eprintln!("td-compositor: VM bridge device disconnected");
                return;
            }
        }
    }
}

fn read_selection(
    admission: &impl crate::allocation::Reservations,
    runtime: &Arc<Mutex<Runtime>>,
    revision: u64,
    deadline: Instant,
) -> Result<Vec<u8>, String> {
    let mut data = Vec::new();
    read_text(admission, runtime, revision, deadline, false, &mut data)
        .map_err(|e| crate::desktop::error_in(admission, e))?;
    Ok(data)
}

#[derive(Debug)]
pub(crate) enum ClipboardError {
    Reason(&'static str),
    Socket(std::io::Error),
    Read(std::io::Error),
}
impl From<&'static str> for ClipboardError {
    fn from(reason: &'static str) -> Self {
        Self::Reason(reason)
    }
}
impl std::fmt::Display for ClipboardError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Reason(reason) => f.write_str(reason),
            Self::Socket(e) => write!(f, "{e}"),
            Self::Read(e) => write!(f, "guest clipboard read: {e}"),
        }
    }
}

pub(crate) fn read_text<'a>(
    admission: &impl crate::allocation::Reservations,
    runtime: &Mutex<Runtime>,
    revision: u64,
    deadline: Instant,
    desktop: bool,
    data: &'a mut Vec<u8>,
) -> Result<&'a str, ClipboardError> {
    data.clear();
    let (mut reader, writer) = UnixStream::pair().map_err(ClipboardError::Socket)?;
    reader
        .set_nonblocking(true)
        .map_err(ClipboardError::Socket)?;
    let file = File::from(OwnedFd::from(writer));
    let cached = runtime
        .lock()
        .map_err(|_| "runtime lock poisoned")?
        .clipboard_get(
            admission,
            revision,
            TransferEndpoint::from_file(file),
            desktop,
        )?;
    if let Some(bytes) = cached {
        crate::allocation::extend_from_slice_in(admission, data, &bytes)
            .map_err(|_| ClipboardError::Reason(""))?;
    } else {
        let mut buffer = [0; 4096];
        loop {
            runtime
                .lock()
                .map_err(|_| "runtime lock poisoned")?
                .clipboard_check(revision, desktop)?;
            if Instant::now() >= deadline {
                return Err(ClipboardError::Reason("guest clipboard source timed out"));
            }
            match reader.read(&mut buffer) {
                Ok(0) => break,
                Ok(n) => {
                    if data.len() + n > wire::MAX_TEXT {
                        return Err(ClipboardError::Reason("guest clipboard exceeds 64 KiB"));
                    }
                    crate::allocation::extend_from_slice_in(
                        admission,
                        data,
                        buffer.get(..n).ok_or("clipboard read length")?,
                    )
                    .map_err(|_| ClipboardError::Reason(""))?;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(e) => return Err(ClipboardError::Read(e)),
            }
        }
    }
    runtime
        .lock()
        .map_err(|_| "runtime lock poisoned")?
        .clipboard_check(revision, desktop)?;
    if desktop {
        return std::str::from_utf8(data)
            .map_err(|_| ClipboardError::Reason("desktop selection is not text"));
    }
    if data.is_empty() {
        return Err(ClipboardError::Reason(
            "guest clipboard source returned no text",
        ));
    }
    wire::text(data).map_err(ClipboardError::Reason)
}

fn publish_feed(path: &Path, bytes: &[u8]) -> Result<(), String> {
    wire::feed(bytes)?;
    if bytes.is_empty() {
        return match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(format!("clear VM feed configuration: {e}")),
        };
    }
    publish_public(path, bytes)
}

fn publish_public(path: &Path, bytes: &[u8]) -> Result<(), String> {
    publish_request(path, bytes, true)
}

fn publish_request(path: &Path, bytes: &[u8], reuse: bool) -> Result<(), String> {
    if let Ok(file) = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(path)
    {
        let mut current = Vec::new();
        let meta = file.metadata().map_err(|e| e.to_string())?;
        if !meta.is_file() {
            return Err("invalid VM public configuration type".into());
        }
        if reuse
            && meta.uid() == fs::metadata("/proc/self").map_err(|e| e.to_string())?.uid()
            && meta.nlink() == 1
            && meta.mode() & 0o022 == 0
            && file
                .take((bytes.len() + 1) as u64)
                .read_to_end(&mut current)
                .is_ok()
            && current == bytes
        {
            return Ok(());
        }
    }
    let mut nonce = [0; 16];
    File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut nonce))
        .map_err(|e| format!("name VM public staging file: {e}"))?;
    let temp = path.with_extension(format!("tmp-{:032x}", u128::from_le_bytes(nonce)));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o644)
        .open(&temp)
        .map_err(|e| format!("stage VM public configuration: {e}"))?;
    let result = (|| {
        file.write_all(bytes).map_err(|e| e.to_string())?;
        file.set_permissions(fs::Permissions::from_mode(0o644))
            .map_err(|e| e.to_string())?;
        fs::rename(&temp, path).map_err(|e| format!("publish VM public configuration: {e}"))
    })();
    let _ = fs::remove_file(temp);
    result
}

fn guest_key(
    request: &Path,
    response: &Path,
    bytes: &[u8],
    compositor: u32,
    human: u32,
) -> Result<Vec<u8>, String> {
    let id = wire::git_key::identity(bytes)?;
    for (path, owner) in [(request, compositor), (response, human)] {
        let parent = path.parent().ok_or("VM key endpoint has no parent")?;
        let meta =
            fs::symlink_metadata(parent).map_err(|e| format!("inspect VM key runtime: {e}"))?;
        if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 {
            return Err("VM key runtime has an untrusted type, owner or mode".into());
        }
    }
    publish_public(request, bytes)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(response)
        .map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                "Guest Git key pending; retry once the guest helper has generated it".into()
            } else {
                format!("open guest public key: {e}")
            }
        })?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != human || meta.nlink() != 1 || meta.mode() & 0o022 != 0 {
        return Err("guest public key has an untrusted type, owner or mode".into());
    }
    let mut reply = Vec::new();
    file.take((wire::git_key::LIMIT + 1) as u64)
        .read_to_end(&mut reply)
        .map_err(|e| e.to_string())?;
    wire::git_key::parse(&reply, id)?;
    Ok(reply)
}

fn guest_workspace(
    request: &Path,
    response: &Path,
    bytes: &[u8],
    compositor: u32,
    human: u32,
    ensure: bool,
) -> Result<Vec<u8>, String> {
    let plan = wire::workspace::Plan::parse(bytes)?;
    trusted_workspace_directories(request, response, compositor, human)?;
    // Replacing the request allows an explicit retry after a failed clone.
    publish_request(request, bytes, ensure)?;
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(response)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound && ensure => {
            return Ok(wire::workspace::pending(&plan));
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(
                "Guest workspace preparation pending; retry clone to inspect completion".into(),
            );
        }
        Err(e) => return Err(format!("read workspace status: {e}")),
    };
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != human || meta.nlink() != 1 || meta.mode() & 0o022 != 0 {
        return Err("untrusted workspace response".into());
    }
    let mut reply = Vec::new();
    file.take(4097)
        .read_to_end(&mut reply)
        .map_err(|e| e.to_string())?;
    if reply.len() > 4096 {
        return Err("workspace response exceeds limit".into());
    }
    if ensure {
        wire::workspace::progress(&reply, &plan)?;
    } else {
        wire::workspace::status(&reply, &plan)?;
    }
    Ok(reply)
}

/// Observe a completed workspace without publishing or repairing anything.
/// Terminal launch is downstream of preparation: a launch request must not
/// itself become a retry, nor replace the inode the guest worker watches.
fn ready_workspace(
    request: &Path,
    response: &Path,
    bytes: &[u8],
    plan: &wire::workspace::Plan,
    compositor: u32,
    human: u32,
) -> Result<Vec<u8>, String> {
    trusted_workspace_directories(request, response, compositor, human)?;
    let current = read_workspace_endpoint(request, compositor, bytes.len(), "request")?;
    if current != bytes {
        return Err("workspace request does not match terminal plan".into());
    }
    let reply = read_workspace_endpoint(response, human, 4096, "response")?;
    wire::workspace::parse_ready(&reply, plan)?;
    // Notice a concurrent explicit retry before handing the already-read
    // status to the launcher. Replacement with identical safe bytes is the
    // same plan; any semantically different replacement is refused here.
    if read_workspace_endpoint(request, compositor, bytes.len(), "request")? != bytes {
        return Err("workspace request changed during terminal launch".into());
    }
    Ok(reply)
}

fn trusted_workspace_directories(
    request: &Path,
    response: &Path,
    compositor: u32,
    human: u32,
) -> Result<(), String> {
    for (path, owner) in [(request, compositor), (response, human)] {
        let meta = fs::symlink_metadata(path.parent().ok_or("workspace endpoint has no parent")?)
            .map_err(|e| e.to_string())?;
        if !meta.is_dir() || meta.uid() != owner || meta.mode() & 0o022 != 0 {
            return Err("untrusted workspace endpoint directory".into());
        }
    }
    Ok(())
}

fn read_workspace_endpoint(
    path: &Path,
    owner: u32,
    limit: usize,
    endpoint: &str,
) -> Result<Vec<u8>, String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(0x20000 | 0x800)
        .open(path)
        .map_err(|e| format!("open workspace {endpoint}: {e}"))?;
    let meta = file.metadata().map_err(|e| e.to_string())?;
    if !meta.is_file() || meta.uid() != owner || meta.nlink() != 1 || meta.mode() & 0o022 != 0 {
        return Err(format!("untrusted workspace {endpoint}"));
    }
    let mut bytes = Vec::new();
    file.take((limit + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read workspace {endpoint}: {e}"))?;
    if bytes.len() > limit {
        return Err(format!("workspace {endpoint} exceeds limit"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::indexing_slicing
    )]
    use super::*;
    use crate::{
        buffer::Surface,
        framebuffer::Framebuffer,
        scene::{SurfaceKey, SHM_XRGB8888},
    };
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);

    struct Fixture {
        dir: std::path::PathBuf,
        runtime: Arc<Mutex<Runtime>>,
        /// The clipboard writer's queue, held so an import has a writer.
        _writes: mpsc::Receiver<ClipboardWrite>,
    }
    impl Fixture {
        fn new() -> Self {
            let dir = std::env::temp_dir().join(format!(
                "td-vm-guest-{}-{}",
                std::process::id(),
                SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&dir).unwrap();
            let framebuffer = Framebuffer::test_file(&dir.join("fb"), 120, 100, 480).unwrap();
            let mut runtime = Runtime::new(framebuffer);
            runtime
                .commit(
                    SurfaceKey {
                        client: 1,
                        object: 1,
                    },
                    Surface::from_shm_pixels(100, 100, vec![255; 40000], SHM_XRGB8888).unwrap(),
                )
                .unwrap();
            let (writer, writes) = mpsc::sync_channel(2);
            runtime.clipboard_writer(Some(writer));
            Self {
                dir,
                runtime: Arc::new(Mutex::new(runtime)),
                _writes: writes,
            }
        }
        fn request(
            &self,
            session: &mut Session,
            id: u64,
            verb: &str,
            revision: u64,
            data: &[u8],
        ) -> wire::Message {
            session.handle(
                wire::Message::new(id, verb, revision, data.to_vec()),
                &self.runtime,
                &self.dir.join("feed"),
                &mut |_| Ok(()),
            )
        }
    }

    #[test]
    fn task_terminal_requires_the_exact_ready_plan_before_launching() {
        let plan = wire::workspace::example();
        let different = wire::workspace::Plan {
            branch: "different".into(),
            ..plan.clone()
        };
        let launches = std::cell::Cell::new(0usize);
        for status in [
            wire::workspace::pending(&plan),
            wire::workspace::failure(&plan, "failed"),
            wire::workspace::ready(&different),
        ] {
            assert!(
                launch_task_terminal(&status, &plan, wire::WORKSPACE_TERMINAL, &mut |_| {
                    launches.set(launches.get().saturating_add(1));
                    Ok(())
                })
                .is_err()
            );
        }
        assert_eq!(launches.get(), 0);
        launch_task_terminal(
            &wire::workspace::ready(&plan),
            &plan,
            wire::WORKSPACE_TERMINAL,
            &mut |_| {
                launches.set(launches.get().saturating_add(1));
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(launches.get(), 1);
    }

    #[test]
    fn ready_task_launch_selects_the_exact_authority_kind() {
        let plan = wire::workspace::example();
        let verb = wire::WORKSPACE_TERMINAL;
        let mut selections = Vec::new();
        let mut launch = |terminal| {
            selections.push(match terminal {
                crate::authority::Program::Task => wire::WORKSPACE_TERMINAL,
                _ => "wrong terminal",
            });
            Ok(())
        };
        for status in [
            wire::workspace::pending(&plan),
            wire::workspace::failure(&plan, "failed"),
            wire::workspace::ready(&wire::workspace::Plan {
                branch: "other".into(),
                ..plan.clone()
            }),
        ] {
            assert!(launch_task_terminal(&status, &plan, verb, &mut launch).is_err());
        }
        launch_task_terminal(&wire::workspace::ready(&plan), &plan, verb, &mut launch).unwrap();
        assert_eq!(selections, [verb]);
        assert!(
            launch_task_terminal(&wire::workspace::ready(&plan), &plan, verb, &mut |_| Err(
                "authority unavailable".into()
            ))
            .is_err()
        );
        for unknown in ["unknown", "workspace-codex", "workspace-claude"] {
            assert!(launch_task_terminal(
                &wire::workspace::ready(&plan),
                &plan,
                unknown,
                &mut |_| panic!("unknown selection reached authority")
            )
            .is_err());
        }
    }

    #[test]
    fn task_requests_refuse_bad_plans_and_revisions_before_launching() {
        let fixture = Fixture::new();
        let mut session = Session::new(crate::allocation::Alloc::UNLIMITED);
        for (revision, data) in [(1, wire::workspace::example().encode()), (0, vec![])] {
            let mut launched = false;
            let reply = session.handle(
                wire::Message::new(1, wire::WORKSPACE_TERMINAL, revision, data),
                &fixture.runtime,
                &fixture.dir.join("feed"),
                &mut |_| {
                    launched = true;
                    Ok(())
                },
            );
            assert_eq!(reply.verb, wire::ERROR);
            assert!(!launched);
        }
    }

    #[test]
    fn task_terminal_observes_a_ready_workspace_without_publishing() {
        let f = Fixture::new();
        let uid = fs::metadata(&f.dir).unwrap().uid();
        let request = f.dir.join("vm-workspace");
        let response = f.dir.join("workspace-reply");
        let plan = wire::workspace::example();
        let encoded = plan.encode();
        fs::write(&response, wire::workspace::ready(&plan)).unwrap();
        assert!(ready_workspace(&request, &response, &encoded, &plan, uid, uid).is_err());
        assert!(
            !request.exists(),
            "terminal launch published a missing request"
        );

        let mut different = plan.clone();
        different.branch = "different".into();
        fs::write(&request, different.encode()).unwrap();
        let original = fs::metadata(&request).unwrap().ino();
        assert!(ready_workspace(&request, &response, &encoded, &plan, uid, uid).is_err());
        assert_eq!(fs::metadata(&request).unwrap().ino(), original);
        assert_eq!(fs::read(&request).unwrap(), different.encode());

        fs::write(&request, &encoded).unwrap();
        let original = fs::metadata(&request).unwrap().ino();
        fs::write(&response, wire::workspace::pending(&plan)).unwrap();
        assert!(ready_workspace(&request, &response, &encoded, &plan, uid, uid).is_err());
        assert_eq!(fs::metadata(&request).unwrap().ino(), original);
        fs::write(&response, wire::workspace::ready(&plan)).unwrap();
        assert_eq!(
            ready_workspace(&request, &response, &encoded, &plan, uid, uid).unwrap(),
            wire::workspace::ready(&plan)
        );
        assert_eq!(fs::metadata(&request).unwrap().ino(), original);
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    #[test]
    fn poweroff_is_explicit_empty_and_replaces_only_its_request() {
        let f = Fixture::new();
        let mut session = Session::new(crate::allocation::Alloc::UNLIMITED);
        let request = f.dir.join("vm-poweroff");
        for (revision, data) in [(1, &b""[..]), (0, &b"reboot"[..])] {
            assert_eq!(
                f.request(&mut session, 1, wire::POWEROFF, revision, data)
                    .verb,
                wire::ERROR
            );
            assert!(!request.exists());
        }
        let reply = f.request(&mut session, 2, wire::POWEROFF, 0, b"");
        assert_eq!(reply.verb, wire::OK);
        assert_eq!(reply.data, wire::POWER_QUEUED);
        assert_eq!(fs::read(&request).unwrap(), wire::POWER_RECORD);
        let held = File::open(&request).unwrap();
        let previous = held.metadata().unwrap().ino();
        assert_eq!(
            f.request(&mut session, 3, wire::POWEROFF, 0, b"").verb,
            wire::OK
        );
        assert_ne!(fs::metadata(&request).unwrap().ino(), previous);
        assert!(!f.dir.join("vm-workspace").exists());
    }

    #[test]
    fn vm_clipboard_is_explicit_single_use_and_revision_bound() {
        let f = Fixture::new();
        let mut s = Session::new(crate::allocation::Alloc::UNLIMITED);
        assert_eq!(f.request(&mut s, 1, wire::PUT, 0, b"bad").verb, wire::ERROR);
        let snapshot = f.request(&mut s, 2, wire::SNAPSHOT, 0, b"");
        assert_eq!(snapshot.verb, wire::OK);
        let text = "hello\n世界\tlast".as_bytes();
        assert_eq!(
            f.request(&mut s, 2, wire::PUT, snapshot.revision, text)
                .verb,
            wire::OK
        );
        assert_eq!(
            f.request(&mut s, 2, wire::PUT, snapshot.revision, b"replay")
                .verb,
            wire::ERROR
        );
        let empty_snapshot = f.request(&mut s, 9, wire::SNAPSHOT, 0, b"");
        assert_eq!(
            f.request(&mut s, 9, wire::PUT, empty_snapshot.revision, b"")
                .verb,
            wire::ERROR
        );
        let snapshot = f.request(&mut s, 3, wire::SNAPSHOT, 0, b"");
        let result = f.request(&mut s, 3, wire::GET, snapshot.revision, b"");
        assert_eq!(result.verb, wire::OK);
        assert_eq!(result.data, text);
        let snapshot = f.request(&mut s, 4, wire::SNAPSHOT, 0, b"");
        f.runtime
            .lock()
            .unwrap()
            .vm_put(snapshot.revision, b"newer".to_vec())
            .unwrap();
        assert_eq!(
            f.request(&mut s, 4, wire::PUT, snapshot.revision, b"stale")
                .verb,
            wire::ERROR
        );
        let snapshot = f.request(&mut s, 5, wire::SNAPSHOT, 0, b"");
        s.lease = Some((
            5,
            snapshot.revision,
            Instant::now() - Duration::from_secs(1),
        ));
        assert_eq!(
            f.request(&mut s, 5, wire::GET, snapshot.revision, b"").verb,
            wire::ERROR
        );
    }

    #[test]
    fn clipboard_reads_reuse_the_callers_storage_under_its_allowance() {
        let fixture = Fixture::new();
        let revision = {
            let mut runtime = fixture.runtime.lock().unwrap();
            let revision = runtime.vm_snapshot().unwrap();
            runtime.vm_put(revision, b"selection".to_vec()).unwrap();
            runtime.vm_snapshot().unwrap()
        };
        let mut bytes = Vec::new();
        let deadline = Instant::now() + wire::TIMEOUT;
        crate::allocation::with_reservation_limit(0, || {
            assert!(read_text(
                &crate::allocation::Alloc::new(0),
                &fixture.runtime,
                revision,
                deadline,
                false,
                &mut bytes
            )
            .is_err());
            let admission = crate::allocation::Alloc::new(1);
            for _ in 0..3 {
                assert_eq!(
                    read_text(
                        &admission,
                        &fixture.runtime,
                        revision,
                        deadline,
                        false,
                        &mut bytes
                    )
                    .unwrap(),
                    "selection"
                );
            }
        });
    }

    #[test]
    fn focus_round_trip_cancels_a_snapshot_and_instances_are_independent() {
        let f = Fixture::new();
        let other = Fixture::new();
        let other_revision = {
            let mut runtime = other.runtime.lock().unwrap();
            let revision = runtime.vm_snapshot().unwrap();
            runtime.vm_put(revision, b"independent".to_vec()).unwrap();
            runtime.vm_snapshot().unwrap()
        };
        let mut session = Session::new(crate::allocation::Alloc::UNLIMITED);
        let snapshot = f.request(&mut session, 8, wire::SNAPSHOT, 0, b"");
        {
            let mut runtime = f.runtime.lock().unwrap();
            runtime
                .command(crate::layout::Command::SwitchWorkspace(2))
                .unwrap();
            assert!(runtime.vm_snapshot().is_err());
            runtime
                .command(crate::layout::Command::SwitchWorkspace(1))
                .unwrap();
        }
        assert_eq!(
            f.request(&mut session, 8, wire::PUT, snapshot.revision, b"stale")
                .verb,
            wire::ERROR
        );
        assert_eq!(
            other.runtime.lock().unwrap().vm_snapshot().unwrap(),
            other_revision
        );
        assert_eq!(
            read_selection(
                &crate::allocation::Alloc::new(usize::MAX),
                &other.runtime,
                other_revision,
                Instant::now() + wire::TIMEOUT
            )
            .unwrap(),
            b"independent"
        );
    }

    #[test]
    fn guest_source_bytes_flow_through_an_owned_endpoint_and_cancel_on_replacement() {
        use crate::runtime::{DataSourceIdentity, KeyboardDelivery, SelectionSource};
        let f = Fixture::new();
        let (receiver, _stop) = f
            .runtime
            .lock()
            .unwrap()
            .subscribe_keyboard(1)
            .unwrap()
            .split();
        let source = SelectionSource {
            identity: DataSourceIdentity {
                client: 1,
                object: 7,
                generation: 42,
            },
            mime_types: Arc::new(vec!["text/plain;charset=utf-8".into()]),
        };
        f.runtime
            .lock()
            .unwrap()
            .set_selection(1, Some(source.clone()))
            .unwrap();
        let revision = f.runtime.lock().unwrap().vm_snapshot().unwrap();
        crate::allocation::with_reservation_limit(0, || {
            assert!(read_selection(
                &crate::allocation::Alloc::new(0),
                &f.runtime,
                revision,
                Instant::now() + wire::TIMEOUT
            )
            .is_err());
        });
        assert!(matches!(
            receiver.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));
        let writer = thread::spawn(move || {
            let KeyboardDelivery::DataSourceSend {
                file, mime_type, ..
            } = receiver.recv_timeout(wire::TIMEOUT).unwrap()
            else {
                panic!("expected a source transfer");
            };
            assert_eq!(mime_type, "text/plain;charset=utf-8");
            file.into_file()
                .write_all("actual source\n世界".as_bytes())
                .unwrap();
            receiver
        });
        assert_eq!(
            read_selection(
                &crate::allocation::Alloc::new(2),
                &f.runtime,
                revision,
                Instant::now() + wire::TIMEOUT
            )
            .unwrap(),
            "actual source\n世界".as_bytes()
        );
        let receiver = writer.join().unwrap();
        let runtime = Arc::clone(&f.runtime);
        let empty = thread::spawn(move || {
            read_selection(
                &crate::allocation::Alloc::new(usize::MAX),
                &runtime,
                revision,
                Instant::now() + wire::TIMEOUT,
            )
        });
        let KeyboardDelivery::DataSourceSend { file, .. } =
            receiver.recv_timeout(wire::TIMEOUT).unwrap()
        else {
            panic!("expected a pending transfer");
        };
        drop(file);
        assert!(empty.join().unwrap().unwrap_err().contains("no text"));
        let runtime = Arc::clone(&f.runtime);
        let reader = thread::spawn(move || {
            read_selection(
                &crate::allocation::Alloc::new(usize::MAX),
                &runtime,
                revision,
                Instant::now() + wire::TIMEOUT,
            )
        });
        let KeyboardDelivery::DataSourceSend { file, .. } =
            receiver.recv_timeout(wire::TIMEOUT).unwrap()
        else {
            panic!("expected a pending transfer");
        };
        f.runtime.lock().unwrap().set_selection(1, None).unwrap();
        assert!(reader.join().unwrap().unwrap_err().contains("changed"));
        drop(file);
    }

    #[test]
    fn imported_selection_uses_the_normal_focused_receive_route() {
        let f = Fixture::new();
        let (writer, receiver) = mpsc::sync_channel(2);
        let mut runtime = f.runtime.lock().unwrap();
        runtime.clipboard_writer(Some(writer));
        let revision = runtime.vm_snapshot().unwrap();
        runtime.vm_put(revision, b"imported".to_vec()).unwrap();
        let source = runtime.selection_for_client(1).2.unwrap().identity;
        let (mut reader, writer) = UnixStream::pair().unwrap();
        reader.set_read_timeout(Some(wire::TIMEOUT)).unwrap();
        let file = TransferEndpoint::from_file(File::from(OwnedFd::from(writer)));
        assert!(runtime
            .send_selection_data(1, source, "text/plain".into(), file)
            .unwrap());
        drop(runtime);
        let mut write = receiver.recv_timeout(wire::TIMEOUT).unwrap();
        write.file.write_all(&write.bytes).unwrap();
        drop(write);
        let mut bytes = Vec::new();
        reader.read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes, b"imported");
    }

    #[test]
    fn provisioned_feed_is_volatile_data_with_a_fixed_authority() {
        let f = Fixture::new();
        let mut s = Session::new(crate::allocation::Alloc::UNLIMITED);
        for endpoint in [
            b"http://host:4".as_slice(),
            b"http://10.0.2.2:4/exec",
            b"http://10.0.2.2:4\n",
        ] {
            assert_eq!(
                f.request(&mut s, 1, wire::FEED, 0, endpoint).verb,
                wire::ERROR
            );
        }
        assert!(!f.dir.join("feed").exists());
        assert_eq!(
            f.request(&mut s, 2, wire::FEED, 0, b"http://10.0.2.2:1234")
                .verb,
            wire::OK
        );
        assert_eq!(
            fs::read(f.dir.join("feed")).unwrap(),
            b"http://10.0.2.2:1234"
        );
        assert_eq!(f.request(&mut s, 3, wire::FEED, 0, b"").verb, wire::OK);
        assert!(!f.dir.join("feed").exists());
    }
    #[test]
    fn git_key_exchange_publishes_only_valid_identity_and_checks_public_reply() {
        let f = Fixture::new();
        let uid = fs::metadata(&f.dir).unwrap().uid();
        let request = f.dir.join("vm-git-identity");
        let response = f.dir.join("git-key");
        let id = "0123456789abcdef0123456789abcdef";
        let key =
            "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEB";
        assert!(guest_key(&request, &response, b"../path", uid, uid).is_err());
        assert!(!request.exists());
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid)
            .unwrap_err()
            .contains("pending"));
        assert_eq!(fs::read(&request).unwrap(), id.as_bytes());
        fs::set_permissions(&request, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid)
            .unwrap_err()
            .contains("pending"));
        assert_eq!(fs::metadata(&request).unwrap().mode() & 0o777, 0o644);
        let alias = f.dir.join("request-alias");
        fs::hard_link(&request, &alias).unwrap();
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid)
            .unwrap_err()
            .contains("pending"));
        assert_eq!(fs::metadata(&request).unwrap().nlink(), 1);
        assert_ne!(
            fs::metadata(&request).unwrap().ino(),
            fs::metadata(&alias).unwrap().ino()
        );
        let reply = wire::git_key::encode(id, key).unwrap();
        fs::write(&response, &reply).unwrap();
        fs::set_permissions(&response, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(
            guest_key(&request, &response, id.as_bytes(), uid, uid).unwrap(),
            reply
        );
        assert!(guest_key(
            &request,
            &response,
            b"1123456789abcdef0123456789abcdef",
            uid,
            uid
        )
        .is_err());
        fs::set_permissions(&response, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid).is_err());
        fs::set_permissions(&response, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid + 1).is_err());
        fs::write(&response, [reply, b"PRIVATE DATA".to_vec()].concat()).unwrap();
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid).is_err());
        fs::remove_file(&response).unwrap();
        std::os::unix::fs::symlink(&request, &response).unwrap();
        assert!(guest_key(&request, &response, id.as_bytes(), uid, uid).is_err());
        assert_eq!(fs::read(&request).unwrap(), id.as_bytes());
    }

    #[test]
    fn automatic_workspace_polling_preserves_request_inode_even_after_failure() {
        let f = Fixture::new();
        let uid = fs::metadata("/proc/self").unwrap().uid();
        let request = f.dir.join("vm-workspace");
        let response = f.dir.join("workspace-reply");
        let plan = wire::workspace::example();
        let encoded = plan.encode();
        assert!(encoded.len() > 129);
        assert_eq!(
            guest_workspace(&request, &response, &encoded, uid, uid, true).unwrap(),
            wire::workspace::pending(&plan)
        );
        let first = File::open(&request).unwrap();
        for reply in [
            None,
            Some(wire::workspace::failure(&plan, "host unavailable")),
            Some(wire::workspace::ready(&plan)),
        ] {
            if let Some(reply) = &reply {
                fs::write(&response, reply).unwrap();
            }
            let observed = guest_workspace(&request, &response, &encoded, uid, uid, true).unwrap();
            assert_eq!(
                observed,
                reply.unwrap_or_else(|| wire::workspace::pending(&plan))
            );
            assert_eq!(
                first.metadata().unwrap().ino(),
                fs::metadata(&request).unwrap().ino()
            );
        }
        // Only an explicit Clone asks the helper to retry.
        guest_workspace(&request, &response, &encoded, uid, uid, false).unwrap();
        assert_ne!(
            first.metadata().unwrap().ino(),
            fs::metadata(&request).unwrap().ino()
        );
        let mut other = plan.clone();
        other.branch = "other".into();
        fs::write(&response, wire::workspace::failure(&other, "stale")).unwrap();
        assert!(guest_workspace(&request, &response, &encoded, uid, uid, true).is_err());
    }

    #[test]
    fn workspace_exchange_retries_and_accepts_only_matching_owned_completion() {
        let f = Fixture::new();
        let uid = fs::metadata("/proc/self").unwrap().uid();
        let request = f.dir.join("vm-workspace");
        let response = f.dir.join("workspace-reply");
        let plan = wire::workspace::example();
        let encoded = plan.encode();
        assert!(guest_workspace(&request, &response, b"invalid", uid, uid, false).is_err());
        assert!(!request.exists());
        assert!(
            guest_workspace(&request, &response, &encoded, uid, uid, false)
                .unwrap_err()
                .contains("pending")
        );
        let first = fs::metadata(&request).unwrap();
        fs::write(&response, wire::workspace::ready(&plan)).unwrap();
        assert!(guest_workspace(&request, &response, &encoded, uid, uid, false).is_ok());
        assert_ne!(first.ino(), fs::metadata(&request).unwrap().ino());
        let mut other = plan.clone();
        other.commit = "b".repeat(40);
        fs::write(&response, wire::workspace::ready(&other)).unwrap();
        assert!(guest_workspace(&request, &response, &encoded, uid, uid, false).is_err());
        fs::write(
            &response,
            wire::workspace::failure(&plan, "Git clone failed"),
        )
        .unwrap();
        assert!(
            guest_workspace(&request, &response, &encoded, uid, uid, false)
                .unwrap_err()
                .contains("Git clone failed")
        );
        fs::set_permissions(&response, fs::Permissions::from_mode(0o666)).unwrap();
        assert!(
            guest_workspace(&request, &response, &encoded, uid, uid, false)
                .unwrap_err()
                .contains("untrusted")
        );
        assert!(guest_workspace(&request, &response, &encoded, uid + 1, uid, false).is_err());
    }
}
