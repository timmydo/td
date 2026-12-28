//! Browser attachments live in the paired handler only. No guest text
//! enters HTML, a command line, the repository or the review log.
use super::*;
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::process::{Child, Command, Stdio};

const IDLE: Duration = Duration::from_secs(30);
const CHUNK: usize = 48 * 1024;

#[derive(Clone, Copy)]
pub(super) struct Guest<'a> {
    pub(super) name: &'a str,
    user: &'a str,
    host: &'a str,
    port: &'a str,
}

fn registry<'a>(site: &str, text: &'a str) -> io::Result<[Option<Guest<'a>>; 16]> {
    let mut guests = [None; 16];
    let mut lines = text.lines();
    if lines.next() != Some(site) {
        return Err(invalid());
    }
    for line in lines {
        let mut fields = line.split(' ');
        let name = fields.next().ok_or_else(invalid)?;
        let user = fields.next().ok_or_else(invalid)?;
        let host = fields.next().ok_or_else(invalid)?;
        let port = fields.next().ok_or_else(invalid)?;
        if fields.next().is_some()
            || !valid_host(name)
            || name.contains('.')
            || !name.starts_with(|c: char| c.is_ascii_lowercase())
            || !valid_actor(user)
            || user.contains('@')
            || !valid_host(host)
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().unwrap_or(0) == 0
            || guests.iter().flatten().any(|g: &Guest| g.name == name)
        {
            return Err(invalid());
        }
        *guests
            .iter_mut()
            .find(|g| g.is_none())
            .ok_or_else(invalid)? = Some(Guest {
            name,
            user,
            host,
            port,
        });
    }
    Ok(guests)
}

fn read<'a>(
    root: &Runtime,
    site: &str,
    buf: &'a mut [u8; 8193],
) -> io::Result<[Option<Guest<'a>>; 16]> {
    let mut path = [0; 128];
    let path = root.path(&mut path, "devboxes")?;
    let (file, meta) = match td_fs::open_real_file(path, "devbox list") {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok([None; 16]),
        other => other?,
    };
    if meta.uid() != root.dir().metadata()?.uid()
        || meta.mode() & 0o7777 != 0o600
        || meta.nlink() != 1
    {
        return Err(invalid());
    }
    let n = io::copy(&mut file.take(8193), &mut &mut buf[..])? as usize;
    let bytes = buf.get(..n).filter(|_| n <= 8192).ok_or_else(invalid)?;
    registry(site, std::str::from_utf8(bytes).map_err(|_| invalid())?)
}

/// The machines that the console is set up for.
pub(super) fn listed<'a>(
    consoles: &Hub,
    site: &str,
    buf: &'a mut [u8; 8193],
) -> io::Result<[Option<Guest<'a>>; 16]> {
    match &consoles.root {
        Some(root) => read(root, site, buf),
        None => Ok([None; 16]),
    }
}

pub(super) fn page(mut out: impl Write, consoles: &Hub, site: &str) -> Result<(), Failure> {
    let mut buf = [0; 8193];
    let list = listed(consoles, site, &mut buf);
    let admission = td_alloc::Alloc::UNLIMITED;
    let mut page = Page {
        admission: &admission,
        body: Vec::new(),
    };
    page.text(include_str!("console.html"))?;
    let mut script = None;
    match list {
        Ok(guests) if guests.iter().any(Option::is_some) => {
            for guest in guests.iter().flatten() {
                page.markup(format_args!(r#"<button data-box="{0}">{0}</button>"#, guest.name))?;
            }
            script = Some(include_str!("console.js"));
        }
        Ok(_) => page.text("<p>No devboxes configured. Follow the browser console setup in td-forge/DEVBOXES.md.</p>")?,
        Err(_) => page.text("<p>Cannot read the devbox list for this origin. Check the handler configuration.</p>")?,
    }
    page.text("</div></aside>")?;
    if let Some(js) = script {
        page.text("<script>")?;
        page.text(js)?;
        page.text("</script>")?;
    }
    page_headers(&mut out, "200 OK", script.map(Script::Console))?;
    finish(out, &page.body)
}

struct Connection {
    child: Child,
    stream: UnixStream,
    owner: Digest32,
    nonce: Digest32,
    expires: Instant,
}

impl Drop for Connection {
    fn drop(&mut self) {
        let _ = self.stream.shutdown(Shutdown::Both);
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

type Slots = [Option<Connection>; 4];

/// Keep filesystem and process operations outside the review session
/// lock. Only the console takes both locks, always slots first.
pub(super) struct Hub {
    root: Option<Runtime>,
    slots: Mutex<Slots>,
}

impl Hub {
    pub(super) fn new(table: &Sessions) -> io::Result<Self> {
        Ok(Self {
            root: table
                .passkeys
                .as_ref()
                .map(|store| store.root.try_clone())
                .transpose()?,
            slots: Mutex::new(std::array::from_fn(|_| None)),
        })
    }

    pub(super) fn sweep(&self, sessions: &Mutex<Sessions>) {
        if let Ok(mut slots) = self.slots.lock() {
            let active = sessions.lock().map(|s| s.active).unwrap_or([None; 16]);
            expire(&mut slots, &active, Instant::now());
        }
    }
}

fn expire(slots: &mut Slots, active: &[Option<Link>], now: Instant) {
    for slot in slots {
        if slot.as_ref().is_some_and(|c| {
            now >= c.expires
                || !active
                    .iter()
                    .flatten()
                    .any(|l| now < l.expires && td_primitives::ct::eq(&c.owner, &l.hash))
        }) {
            *slot = None;
        }
    }
}

fn ssh(root: &Runtime, guest: Guest<'_>) -> io::Result<Command> {
    let mut dir = [0; 128];
    let mut key = [0; 80];
    let mut pins = [0; 96];
    let mut alias = [0; 96];
    let name = guest.name;
    // A missing -i file can make a client try its default identities.
    for suffix in ["key", "hosts"] {
        let mut file = [0; 80];
        let file =
            format_into(&mut file, format_args!("{name}.{suffix}")).map_err(|_| invalid())?;
        let (_, meta) = td_fs::open_real_file(root.path(&mut dir, file)?, "devbox SSH file")?;
        if meta.uid() != root.dir().metadata()?.uid()
            || meta.nlink() != 1
            || (suffix == "key" && meta.mode() & 0o7777 != 0o600)
            || meta.mode() & 0o7133 != 0
            || !(1..=65536).contains(&meta.len())
        {
            return Err(invalid());
        }
    }
    let mut cmd = Command::new("/bin/ssh");
    cmd.env_clear()
        .env("HOME", "/")
        .current_dir(root.path(&mut dir, ".")?)
        .args([
            "-T",
            "-F",
            "none",
            "-oBatchMode=yes",
            "-oIdentitiesOnly=yes",
            "-oIdentityAgent=none",
            "-oStrictHostKeyChecking=yes",
            "-oGlobalKnownHostsFile=none",
            "-oHostKeyAlgorithms=ssh-ed25519",
            "-oClearAllForwardings=yes",
            "-oConnectTimeout=8",
            "-oServerAliveInterval=10",
            "-oServerAliveCountMax=2",
        ])
        .arg(
            format_into(
                &mut pins,
                format_args!("-oUserKnownHostsFile=./{name}.hosts"),
            )
            .map_err(|_| invalid())?,
        )
        .arg(
            format_into(&mut alias, format_args!("-oHostKeyAlias={name}"))
                .map_err(|_| invalid())?,
        )
        .arg("-i")
        .arg(format_into(&mut key, format_args!("./{name}.key")).map_err(|_| invalid())?)
        .args([
            "-p",
            guest.port,
            "-l",
            guest.user,
            guest.host,
            "/bin/td-mux",
            "console",
        ]);
    Ok(cmd)
}

impl Connection {
    fn start(
        cmd: &mut Command,
        owner: Digest32,
        expires: Instant,
        hello: &[u8],
    ) -> io::Result<Self> {
        let (mut stream, peer) = UnixStream::pair()?;
        stream.set_read_timeout(Some(Duration::from_millis(1)))?;
        stream.set_write_timeout(Some(Duration::from_millis(250)))?;
        stream.write_all(hello)?;
        let child = cmd
            .stdin(OwnedFd::from(peer.try_clone()?))
            .stdout(OwnedFd::from(peer))
            .stderr(Stdio::null())
            .spawn()?;
        Ok(Self {
            child,
            stream,
            owner,
            nonce: [0; 32],
            expires,
        })
    }
}

/// Each accepted exchange spends its nonce, including polls with no
/// keyboard input. Never replay keys after a lost response.
fn exchange(
    hub: &Hub,
    sessions: &Mutex<Sessions>,
    site: &str,
    owner: Digest32,
    event: &str,
    output: &mut [u8],
) -> io::Result<usize> {
    let mut slots = hub.slots.lock().map_err(|_| invalid())?;
    let active = sessions.lock().map_err(|_| invalid())?.active;
    let now = Instant::now();
    expire(&mut slots, &active, now);
    let expires = active
        .iter()
        .flatten()
        .find(|l| td_primitives::ct::eq(&l.hash, &owner) && now < l.expires)
        .ok_or_else(invalid)?
        .expires
        .min(now + IDLE);
    let (op, rest) = event.split_once('.').ok_or_else(invalid)?;
    let (id, payload) = rest.split_once('.').ok_or_else(invalid)?;
    let mut data = [0; 480];
    let n = td_encoding::from_hex_into(payload.as_bytes(), &mut data).ok_or_else(invalid)?;
    let data = data.get(..n).ok_or_else(invalid)?;
    let slot = if op == "open" {
        match data {
            [1, 0] => (),
            [1, len, tail @ ..]
                if (1..=32).contains(len) && tail.len() == usize::from(*len) + 4 => {}
            _ => return Err(invalid()),
        }
        let root = hub.root.as_ref().ok_or_else(invalid)?;
        let mut buf = [0; 8193];
        let guest = read(root, site, &mut buf)?
            .into_iter()
            .flatten()
            .find(|g| g.name == id)
            .ok_or_else(invalid)?;
        let slot = slots.iter_mut().find(|s| s.is_none()).ok_or_else(invalid)?;
        *slot = Some(Connection::start(
            &mut ssh(root, guest)?,
            owner,
            expires,
            data,
        )?);
        slot
    } else {
        let nonce = checks::digest(id).map_err(|_| invalid())?;
        slots
            .iter_mut()
            .find(|s| {
                s.as_ref().is_some_and(|c| {
                    td_primitives::ct::eq(&c.owner, &owner)
                        && td_primitives::ct::eq(&c.nonce, &nonce)
                })
            })
            .ok_or_else(invalid)?
    };
    let mut connection = slot.take().ok_or_else(invalid)?;
    match op {
        "close" if data.is_empty() => return Ok(0),
        "io" => connection.stream.write_all(data)?,
        "open" => (),
        _ => return Err(invalid()),
    }
    let mut buf = [0; CHUNK];
    let n = match connection.stream.read(&mut buf) {
        Ok(0) => return Err(invalid()),
        Ok(n) => n,
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut | io::ErrorKind::Interrupted
            ) =>
        {
            0
        }
        Err(e) => return Err(e),
    };
    connection.expires = expires;
    connection.nonce = random()?;
    let (token, body) = output.split_at_mut_checked(64).ok_or_else(invalid)?;
    td_encoding::hex_into(&connection.nonce, token).ok_or_else(invalid)?;
    let used =
        td_encoding::base64_into(buf.get(..n).ok_or_else(invalid)?, body).ok_or_else(invalid)?;
    *slot = Some(connection);
    Ok(64 + used)
}

pub(super) fn event(
    out: impl Write,
    hub: &Hub,
    sessions: &Mutex<Sessions>,
    site: &str,
    owner: Digest32,
    event: &str,
) -> Result<(), Failure> {
    let mut bytes = [0; 64 + CHUNK / 3 * 4];
    let result = exchange(hub, sessions, site, owner, event, &mut bytes);
    match result {
        Ok(n) => respond(out, "200 OK", bytes.get(..n).ok_or_else(invalid)?),
        Err(_) => respond(out, "409 Conflict", b"Devbox connection unavailable."),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::indexing_slicing)]
mod tests {
    use super::*;

    #[test]
    fn private_configuration_binds_the_origin_and_a_unique_name() {
        let valid = "forge.test\nlab alex 127.0.0.1 2222\n";
        assert_eq!(
            registry("forge.test", valid).unwrap()[0].unwrap().name,
            "lab"
        );
        assert!(registry("elsewhere.test", valid).is_err());
        for line in [
            "lab user other 22",
            "../lab user host 22",
            "test -user host 22",
            "test user -host 22",
            "test user host 0",
            "test user host 22 more",
        ] {
            assert!(registry("forge.test", &format!("{valid}{line}")).is_err());
        }
    }

    #[test]
    fn one_cookie_and_one_use_per_exchange() {
        let now = Instant::now();
        let mut table = Sessions::new().unwrap();
        let owner = cookie(&format!(
            "{COOKIE}={}",
            Sessions::activate(&mut table.active, now).unwrap()
        ))
        .unwrap();
        let other = cookie(&format!(
            "{COOKIE}={}",
            Sessions::activate(&mut table.active, now).unwrap()
        ))
        .unwrap();
        let mut cmd = Command::new("/bin/cat");
        let mut conn = Connection::start(&mut cmd, owner, now + IDLE, b"").unwrap();
        conn.nonce = [0xab; 32];
        let hub = Hub::new(&table).unwrap();
        hub.slots.lock().unwrap()[0] = Some(conn);
        let table = Mutex::new(table);
        let request = format!("io.{}.7800", "ab".repeat(32));
        let mut out = [0; 1024];
        assert!(exchange(&hub, &table, "site", other, &request, &mut out).is_err());
        let mut n = exchange(&hub, &table, "site", owner, &request, &mut out).unwrap();
        assert!(exchange(&hub, &table, "site", owner, &request, &mut out).is_err());
        let deadline = Instant::now() + Duration::from_secs(5);
        while n == 64 {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            let poll = format!("io.{}.", std::str::from_utf8(&out[..64]).unwrap());
            n = exchange(&hub, &table, "site", owner, &poll, &mut out).unwrap();
        }
        assert_eq!(&out[64..n], b"eAA=");
        table.lock().unwrap().remove(Some(owner));
        hub.sweep(&table);
        assert!(hub.slots.lock().unwrap()[0].is_none());
    }
}
