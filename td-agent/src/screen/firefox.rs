//! Read-only Firefox native messaging. Only tab list offsets cross to the browser.
use std::fs;
use std::io::{self, Read, Write};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use td_alloc::Alloc;
use td_fs::HeldLock;

const TIMEOUT: Duration = Duration::from_secs(3);
const PARENT_CHECK: Duration = Duration::from_millis(500);
const MAX: usize = 8192;
const SOCKET: &[u8] = b"firefox-tabs.sock";
const LOCK: &[u8] = b"firefox-tabs.lock";

fn child(a: &Alloc, root: &Path, name: &[u8]) -> io::Result<PathBuf> {
    crate::store::store_child(a, root, &[name]).map_err(|_| io::ErrorKind::OutOfMemory.into())
}

fn invalid() -> io::Error {
    io::ErrorKind::InvalidData.into()
}

struct Host {
    listener: UnixListener,
    socket: PathBuf,
    inode: (u64, u64),
    _lock: HeldLock,
}

impl Host {
    fn bind(a: &Alloc, root: &Path) -> io::Result<Self> {
        td_fs::private_dir(root)?;
        let socket = child(a, root, SOCKET)?;
        td_fs::check_private_socket_parent(&socket)?;
        let lock = crate::store::open_lock(&child(a, root, LOCK)?).map_err(|_| invalid())?;
        // A new proxy can start before the orphan notices reparenting.
        let deadline = Instant::now() + PARENT_CHECK * 4;
        let lock = loop {
            match lock.try_lock() {
                Ok(()) => break HeldLock::new(lock),
                Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => return Err(invalid()),
            }
        };
        if socket.try_exists()? {
            // A killed predecessor may have bound but not yet set 0600.
            let stale = fs::symlink_metadata(&socket)?;
            if !stale.file_type().is_socket() || stale.uid() != fs::metadata(root)?.uid() {
                return Err(invalid());
            }
            fs::remove_file(&socket)?;
        }
        let listener = UnixListener::bind(&socket)?;
        let meta = fs::symlink_metadata(&socket)?;
        let host = Self {
            listener,
            socket,
            inode: (meta.dev(), meta.ino()),
            _lock: lock,
        };
        fs::set_permissions(&host.socket, fs::Permissions::from_mode(0o600))?;
        Ok(host)
    }

    fn relay(
        &self,
        mut input: impl Read + Send + 'static,
        mut output: impl Write,
    ) -> io::Result<()> {
        use std::sync::mpsc::{sync_channel, TryRecvError};
        let wake = td_fs::SocketPath::new(&self.socket)?;
        let (send, replies) = sync_channel(0);
        // Native stdin is a pipe. Read even while idle to release the lock
        // on unload. A stalled frame ends this dedicated process on timeout.
        std::thread::Builder::new().spawn(move || {
            while let Ok(frame) = native_frame(&mut input) {
                if send.send(frame).is_err() {
                    return;
                }
            }
            drop(send);
            // Wake accept after closing the channel, including on idle EOF.
            let _ = td_fs::unix_connect_until(wake.as_path(), Instant::now() + TIMEOUT);
        })?;
        loop {
            let (mut client, _) = self.listener.accept()?;
            match replies.try_recv() {
                Err(TryRecvError::Disconnected) => return Ok(()),
                Ok(_) => return Err(invalid()),
                Err(TryRecvError::Empty) => {}
            }
            let mut offset = [0; 2];
            if client.set_read_timeout(Some(TIMEOUT)).is_err()
                || client.set_write_timeout(Some(TIMEOUT)).is_err()
                || client.write_all(b"T").is_err()
                || client.read_exact(&mut offset).is_err()
            {
                continue;
            }
            let mut buffer = [0; MAX];
            let request = td_alloc::format_into(
                &mut buffer,
                format_args!(r#"{{"op":"tabs","offset":{}}}"#, u16::from_be_bytes(offset)),
            )
            .map_err(|_| invalid())?;
            output.write_all(&(request.len() as u32).to_ne_bytes())?;
            output.write_all(request.as_bytes())?;
            output.flush()?;
            let (buffer, size) = replies.recv_timeout(TIMEOUT).map_err(|_| invalid())?;
            let bytes = buffer.get(..size).ok_or_else(invalid)?;
            // A canceled client must never leave its response for another task.
            let _ = crate::desktop_worker::send(&mut client, bytes);
        }
    }
}

fn native_frame(input: &mut impl Read) -> io::Result<([u8; MAX], usize)> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let size = u32::from_ne_bytes(header) as usize;
    let mut buffer = [0; MAX];
    input.read_exact(
        buffer
            .get_mut(..size)
            .filter(|b| !b.is_empty())
            .ok_or_else(invalid)?,
    )?;
    Ok((buffer, size))
}

impl Drop for Host {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.socket).is_ok_and(|m| (m.dev(), m.ino()) == self.inode) {
            let _ = fs::remove_file(&self.socket);
        }
    }
}

// Firefox keeps the host pipes even if the session proxy crashes. A
// reparented host must give up the tab socket independently of pipe EOF.
fn watch_firefox_proxy(admission: &Alloc, pid: &str) -> Result<(), String> {
    fn parent() -> Option<u32> {
        let mut buf = [0; 1024];
        let n = fs::File::open("/proc/self/status")
            .ok()?
            .read(&mut buf)
            .ok()?;
        buf.get(..n)?
            .split_inclusive(|b| *b == b'\n')
            .find_map(|line| {
                let value = line.strip_prefix(b"PPid:")?.strip_suffix(b"\n")?;
                std::str::from_utf8(value).ok()?.trim().parse().ok()
            })
    }

    let lost = || td_alloc::string_in(admission, "Firefox proxy unavailable.").unwrap_or_default();
    let expected = pid
        .parse::<u32>()
        .ok()
        .filter(|p| *p > 1 && Some(*p) == parent())
        .ok_or_else(lost)?;
    std::thread::Builder::new()
        .spawn(move || loop {
            std::thread::sleep(PARENT_CHECK);
            if parent() != Some(expected) {
                std::process::exit(1);
            }
        })
        .map_err(|_| lost())?;
    Ok(())
}

pub fn firefox_host(admission: &Alloc, root: &Path, proxy_pid: Option<&str>) -> Result<(), String> {
    if let Some(pid) = proxy_pid {
        watch_firefox_proxy(admission, pid)?;
    }
    Host::bind(admission, root)
        .and_then(|host| host.relay(io::stdin(), io::stdout().lock()))
        .map_err(|_| {
            td_alloc::string_in(admission, "Firefox tab host unavailable or disconnected.")
                .unwrap_or_default()
        })
}

/// Local installation check. The result goes to this terminal only.
pub fn firefox_tabs(a: &Alloc, root: &Path, args: &[String]) -> Result<(), String> {
    let error = |msg| td_alloc::string_in(a, msg).unwrap_or_default();
    let offset = match args {
        [] => Some(0),
        [arg] => arg.parse::<u16>().ok(),
        _ => None,
    }
    .ok_or_else(|| error("Usage: td-agent firefox-tabs [offset]"))?;
    let page = request(a, root, offset, || true).ok_or_else(|| {
        error("Could not read Firefox tabs. Check the Firefox extension and native host.")
    })?;
    io::stdout()
        .lock()
        .write_all(page.as_bytes())
        .map_err(|_| error("Cannot print Firefox tabs."))
}

pub(super) fn available(a: &Alloc, root: &Path) -> bool {
    let Ok(socket) = child(a, root, SOCKET) else {
        return false;
    };
    if td_fs::check_private_socket(&socket).is_err() {
        return false;
    }
    // A killed native host can leave a socket behind. A probe that takes
    // the lock gives it back with an unlock (`HeldLock`), so a child another
    // thread forks meanwhile cannot keep it from the next host or probe.
    child(a, root, LOCK)
        .and_then(fs::File::open)
        .is_ok_and(|lock| match lock.try_lock() {
            Ok(()) => {
                drop(HeldLock::new(lock));
                false
            }
            Err(fs::TryLockError::WouldBlock) => true,
            Err(fs::TryLockError::Error(_)) => false,
        })
}

pub(super) fn offset(args: &td_json::Json) -> Option<u16> {
    match args.as_obj()?.len() {
        0 => Some(0),
        1 => u16::try_from(args.get("offset")?.as_u64()?).ok(),
        _ => None,
    }
}

pub(super) fn request(
    a: &Alloc,
    root: &Path,
    offset: u16,
    active: impl Fn() -> bool,
) -> Option<String> {
    if !available(a, root) || !active() {
        return None;
    }
    let deadline = Instant::now() + TIMEOUT;
    let stream = td_fs::unix_connect_until(&child(a, root, SOCKET).ok()?, deadline).ok()?;
    stream.set_write_timeout(Some(TIMEOUT)).ok()?;
    // Recheck after the host accepts. A queued connection may outlive the card.
    let mut peer = Timed { stream, deadline };
    let mut ready = [0];
    peer.read_exact(&mut ready).ok()?;
    if ready != *b"T" || !active() || Instant::now() >= deadline {
        return None;
    }
    peer.stream.write_all(&offset.to_be_bytes()).ok()?;
    let mut buf = [0; MAX];
    let len = crate::desktop_worker::read(&mut peer, &mut buf).ok()?.len();
    if !active() {
        return None;
    }
    render_page(a, offset, buf.get_mut(..len)?)
}

struct Timed {
    stream: UnixStream,
    deadline: Instant,
}
impl Read for Timed {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let left = self
            .deadline
            .checked_duration_since(Instant::now())
            .ok_or(io::ErrorKind::TimedOut)?;
        self.stream.set_read_timeout(Some(left))?;
        self.stream.read(buf)
    }
}

// Browser metadata is display-only. Firefox can display hosts that
// td-url would reject as fetch destinations, including trailing hyphens.
fn display_url(url: &str) -> bool {
    let rest = url
        .strip_prefix("https://")
        .or_else(|| url.strip_prefix("http://"));
    rest.and_then(|s| s.split_once('/'))
        .is_some_and(|(authority, _)| {
            !authority.is_empty()
                && !authority.contains('@')
                && url.bytes().all(|b| b.is_ascii_graphic())
        })
}

fn render_page(a: &Alloc, offset: u16, bytes: &mut [u8]) -> Option<String> {
    use super::Quoted;
    use td_json::arena::{parse, ParseLimits, Token};
    // Five envelope tokens and eleven tokens per five-field row.
    let mut tokens = [Token::EMPTY; 5 + 6 * 11];
    let limits = ParseLimits {
        max_depth: 3,
        max_bytes: MAX,
        max_tokens: tokens.len(),
    };
    let doc = parse(bytes, &mut tokens, limits).ok()?;
    let page = doc.root();
    let rows = page.get("rows")?.as_array()?;
    let more = page.get("more")?.as_bool()?;
    if page.as_object()?.len() != 2 || rows.len() > 6 || (more && rows.len() != 6) {
        return None;
    }
    let mut result = td_alloc::format_in(
        a,
        format_args!("\nUntrusted Firefox tabs at offset {offset}\n"),
    )
    .ok()?;
    let mut ids = [0; 6];
    for (index, row) in rows.enumerate() {
        let id = |key| {
            row.get(key)?
                .as_number()?
                .parse::<u32>()
                .ok()
                .filter(|id| *id > 0)
        };
        let window = id("window")?;
        let tab = id("tab")?;
        let active = row.get("active")?.as_bool()?;
        let title = row.get("title")?.as_str()?;
        let url = row.get("url")?.as_str()?;
        if row.as_object()?.len() != 5
            || ids.contains(&tab)
            || title.chars().count() > 96
            || url.contains(['?', '#', '\\'])
            || url.len() > 512
            || !display_url(url)
        {
            return None;
        }
        let title = if title.contains("://")
            || title.contains(['?', '#'])
            || title.chars().any(crate::tools::hidden)
        {
            ""
        } else {
            title
        };
        *ids.get_mut(index)? = tab;
        td_alloc::write_fmt_in(
            a,
            &mut result,
            format_args!(
                "Window {window} tab {tab} active={active} title={} url={}\n",
                Quoted(title),
                Quoted(url)
            ),
        )
        .ok()?;
    }
    if more {
        let next = offset.checked_add(6)?;
        td_alloc::write_fmt_in(a, &mut result, format_args!("Next offset {next}\n")).ok()?;
    } else if rows.len() == 0 {
        td_alloc::push_str_in(a, &mut result, "No eligible tabs at this offset.\n").ok()?;
    }
    (result.len() <= 7600).then_some(result)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::indexing_slicing)]
    use super::*;
    use crate::screen::{source, tool_command, DesktopTools, Instructions, Mode};
    const FIRST: &str =
        r#"{"window":7,"tab":13,"active":true,"title":"Same","url":"https://one.test/"}"#;
    const SECOND: &str =
        r#"{"window":4,"tab":9,"active":false,"title":"Same","url":"https://two.test/"}"#;

    fn render(a: &Alloc, offset: u16, text: &str) -> Option<String> {
        render_page(a, offset, &mut text.as_bytes().to_vec())
    }

    #[test]
    fn firefox_listing_filters_bad_metadata_and_paginates() {
        let a = Alloc::UNLIMITED;
        let page = |rows: &str| format!(r#"{{"rows":[{rows}],"more":false}}"#);
        assert!(render(&a, 0, &page("")).unwrap().contains("No eligible"));
        for row in [
            FIRST.replace("one.test", "name:pw@one.test"),
            FIRST.replace("one.test/", "one.test/?q=bad"),
            FIRST.replace("one.test/", "one.test/#bad"),
            FIRST.replace("https:", "file:"),
            FIRST.replace("13", "0"),
            FIRST.replace("true", "true,\"private\":true"),
            format!("{FIRST},{FIRST}"),
        ] {
            assert!(render(&a, 0, &page(&row)).is_none());
        }
        let mixed = page(&format!("{FIRST},{SECOND}")).replace("two.test", "dev-.test");
        let shown = render(&a, 0, &mixed).unwrap();
        assert!(shown.contains("one.test") && shown.contains("dev-.test"));
        let title = page(FIRST).replace("Same", "Hi\\nActions 1");
        assert!(!render(&a, 0, &title).unwrap().contains("Actions"));
        let rows = (1..=6)
            .map(|n| FIRST.replace("13", &n.to_string()))
            .collect::<Vec<_>>()
            .join(",");
        let six = page(&rows).replace("false", "true");
        assert!(render(&a, 6, &six).unwrap().ends_with("Next offset 12\n"));
        assert!(render(&a, 0, &page(&format!("{rows},{SECOND}"))).is_none());
        assert!(render(&Alloc::new(0), 0, &page(FIRST)).is_none());
        for raw in [
            r#"{"offset":-1}"#,
            r#"{"offset":65536}"#,
            r#"{"offset":0,"url":""}"#,
            r#"{"offset":"1"}"#,
        ] {
            assert_eq!(offset(&td_json::parse(raw).unwrap()), None);
        }
    }

    #[test]
    fn firefox_tool_uses_a_live_host_and_binds_results_to_the_current_turn() {
        let a = Alloc::UNLIMITED;
        let temp = td_fs::TempDir::new("ff").unwrap();
        let root = temp.path();
        let tools = || {
            let catalog = if available(&a, root) {
                DesktopTools::Firefox
            } else {
                DesktopTools::Standard
            };
            format!(r#"{{{catalog}"messages":[]}}"#)
        };
        assert!(!tools().contains("firefox_tabs"));
        assert!(firefox_host(&Alloc::new(0), root, None).is_err());
        let stale = child(&a, root, SOCKET).unwrap();
        fs::write(&stale, b"keep").unwrap();
        assert!(Host::bind(&a, root).is_err());
        assert_eq!(fs::read(&stale).unwrap(), b"keep");
        fs::remove_file(&stale).unwrap();
        drop(UnixListener::bind(&stale).unwrap());
        fs::set_permissions(&stale, fs::Permissions::from_mode(0o755)).unwrap();
        let host = Host::bind(&a, root).unwrap();
        assert!(Host::bind(&a, root).is_err());
        let catalog = td_json::parse(&tools()).unwrap();
        assert_eq!(
            catalog.get("tools").unwrap().as_arr().unwrap()[0]
                .get_path(&["function", "name"])
                .unwrap()
                .as_str(),
            Some("firefox_tabs")
        );
        let (mut browser, native) = UnixStream::pair().unwrap();
        browser.set_read_timeout(Some(TIMEOUT)).unwrap();
        let service = std::thread::spawn(move || host.relay(native.try_clone().unwrap(), native));
        let extension = std::thread::spawn(move || {
            let mut len = [0; 4];
            browser.read_exact(&mut len).unwrap();
            let mut buf = vec![0; u32::from_ne_bytes(len) as usize];
            browser.read_exact(&mut buf).unwrap();
            assert_eq!(buf, br#"{"op":"tabs","offset":6}"#);
            let reply = format!(r#"{{"rows":[{FIRST},{SECOND}],"more":false}}"#);
            browser
                .write_all(&(reply.len() as u32).to_ne_bytes())
                .unwrap();
            browser.write_all(reply.as_bytes()).unwrap();
            browser.read_exact(&mut len).unwrap();
            browser
                .write_all(&((MAX + 1) as u32).to_ne_bytes())
                .unwrap();
        });
        // No request may reach the live extension without admission.
        assert_eq!(firefox_tabs(&Alloc::new(0), root, &[]), Err(String::new()));
        let checks = std::cell::Cell::new(0);
        assert!(request(&a, root, 42, || {
            checks.set(checks.get() + 1);
            checks.get() == 1
        })
        .is_none());
        assert_eq!(checks.get(), 2);
        let state = Instructions::default();
        let mut initial = String::from("Navigation choices\nRound 1/4\nResult ok 0\n");
        state.system(&a, root, 120, 1, &mut initial).unwrap();
        let answer = crate::client::Completion {
            finish: "tool_calls".into(),
            calls: vec![crate::store::Call {
                id: "1".into(),
                name: "firefox_tabs".into(),
                arguments: r#"{"offset":6}"#.into(),
            }],
            ..Default::default()
        };
        assert!(request(&a, root, 0, || false).is_none());
        let command = tool_command(
            (root, 120u64.to_be_bytes()),
            (root, &source::Repository::installed(), None),
            &state,
            &a,
            &answer,
            Mode::Prompt,
            || true,
        )
        .unwrap();
        assert_eq!(command, "MORE CONTINUE");
        let mut context = String::from("Navigation choices\nRound 2/4\nResult ok 0\n");
        state.system(&a, root, 121, 2, &mut context).unwrap();
        assert!(!context.contains("one.test"));
        {
            let lock = state.current.lock().unwrap();
            let activity = &lock.as_ref().unwrap().progress.activity;
            assert_eq!(activity.len(), 1);
            assert_eq!(activity[0].call.name, "firefox_tabs");
            assert_eq!(activity[0].result, "Completed.");
            for tab in [
                "Window 7 tab 13 active=true title=\"Same\" url=\"https://one.test/\"",
                "Window 4 tab 9 active=false title=\"Same\" url=\"https://two.test/\"",
            ] {
                assert!(activity[0].output.contains(tab));
            }
        }
        let mut fresh = String::from("Navigation choices\nRound 1/4\nResult ok 0\n");
        state.system(&a, root, 150, 1, &mut fresh).unwrap();
        assert!(!fresh.contains("one.test"));
        assert!(request(&a, root, 0, || true).is_none());
        extension.join().unwrap();
        assert!(service.join().unwrap().is_err());
        assert!(!available(&a, root));
    }

    #[test]
    fn a_stopped_host_frees_its_lock_while_a_child_shares_it() {
        let a = Alloc::UNLIMITED;
        let temp = td_fs::TempDir::new("ff-lock").unwrap();
        let root = temp.path();
        let host = Host::bind(&a, root).unwrap();
        let mut sharer = std::process::Command::new("sleep")
            .arg("60")
            .stdin(host._lock.try_clone().unwrap())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .unwrap();
        let live = available(&a, root);
        drop(host);
        // A killed host leaves its socket; the lock says no host is there,
        // though the child still shares the stopped host's descriptor.
        let stale = child(&a, root, SOCKET).and_then(|socket| {
            drop(UnixListener::bind(&socket)?);
            fs::set_permissions(&socket, fs::Permissions::from_mode(0o600))?;
            Ok(available(&a, root))
        });
        let free = child(&a, root, LOCK)
            .and_then(fs::File::open)
            .map(|lock| lock.try_lock().is_ok());
        let running = sharer.try_wait().map(|status| status.is_none());
        sharer.kill().unwrap();
        sharer.wait().unwrap();
        assert!(live);
        assert!(!stale.unwrap());
        assert!(free.unwrap());
        assert!(running.unwrap());
    }
}
