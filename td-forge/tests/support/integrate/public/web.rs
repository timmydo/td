use super::*;

fn cgi(f: &Fixture, method: &str, path: &str, query: &str) -> Command {
    let mut cmd = f.command(&["public-cgi", "site"]);
    cmd.env_clear()
        .env("REQUEST_METHOD", method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query);
    cmd
}

fn get(f: &Fixture, query: &str, status: u16) -> String {
    let response = cgi(f, "GET", "", query).output().unwrap();
    assert!(
        response.status.success(),
        "{}",
        String::from_utf8_lossy(&response.stderr)
    );
    let page = String::from_utf8(response.stdout).unwrap();
    assert!(page.starts_with(&format!("Status: {status} ")), "{page}");
    let (head, body) = page.split_once("\r\n\r\n").unwrap();
    assert!(head.contains("Content-Type: text/html; charset=utf-8"));
    assert!(head.contains("Content-Security-Policy: default-src 'none'"));
    assert!(head.contains("X-Content-Type-Options: nosniff"));
    assert!(head.contains(&format!("Content-Length: {}", body.len())));
    body.to_owned()
}

#[test]
#[ignore = "requires host Git"]
fn tip_pinned_inert_pages() {
    let (f, p) = files("sha256");
    let home = get(&f, "", 200);
    assert!(home.contains(&format!("href=\"?tree={}&amp;path=src\"", p.tip)));
    assert!(home.contains("<bdi>vendor</bdi>") && !home.contains("path=vendor"));
    assert!(!home.contains(TOPIC) && !home.contains(&p.ticket));
    assert_eq!(get(&f, &format!("tree={}", p.tip), 200), home);
    assert!(cgi(&f, "GET", "/", "")
        .output()
        .unwrap()
        .stdout
        .ends_with(home.as_bytes()));
    get(&f, &format!("file={}&path=src", p.tip), 404);
    get(&f, &format!("tree={}&path=src/image", p.tip), 404);
    let tree = get(&f, &format!("tree={}&path=src", p.tip), 200);
    let link = format!("file={}&path=src/code%20%26%20text", p.tip);
    assert!(tree.contains(&link.replace('&', "&amp;")));
    assert!(tree.contains("code &amp; text"));
    let page = get(&f, &link, 200);
    assert!(page.contains("fn &lt;main&gt;()"));
    assert!(page.contains(&format!(
        "href=\"?tree={}&amp;path=src\"><bdi>Parent directory",
        p.tip
    )));
    assert!(!page.contains("<main>()"));
    assert!(get(&f, &format!("file={}&path=src/image", p.tip), 200).contains("Binary"));
    assert!(get(&f, &format!("file={}&path=src/link", p.tip), 200).contains("../repo"));
    for bad in [
        "path=src",
        "tree=xyz",
        "file=",
        "file=0&path=src",
        "tree=0&tree=0",
    ] {
        get(&f, bad, 400);
    }
    for bad in [
        "..",
        "src//x",
        "src/%",
        "%00",
        "src/.Git",
        "src/x&file=y",
        "%2E%2E",
        "src/+",
    ] {
        get(&f, &format!("file={}&path={bad}", p.tip), 400);
    }
    for path in ["vendor", "src/link/db", "not-found"] {
        get(&f, &format!("file={}&path={path}", p.tip), 404);
    }
    let later = next(&f, &p.tip, 5, "private");
    assert_eq!(get(&f, "", 200), home);
    f.run(&publish(&later, &p.tip));
    get(&f, &link, 409);
    assert!(get(&f, "", 200).contains(&later.tip));
    fs::write(f.scratch.join("site/b/snapshot.idx"), []).unwrap();
    let failed = get(&f, "", 500);
    assert!(!failed.contains("site") && !failed.contains(&later.ticket));
}

#[test]
#[ignore = "requires host Git"]
fn raw_names_and_content_stay_data() {
    use std::os::unix::ffi::OsStrExt;
    let (f, base) = start("sha1", "topic");
    f.run(&["init-public", "site"]);
    get(&f, "", 404);
    let root = f.scratch.path();
    let name = std::ffi::OsStr::from_bytes(b"\xff\n<&\"' +%");
    fs::write(root.join(name), b"</code><script>ignored</script>\r\n").unwrap();
    fs::write(root.join("large"), vec![b'a'; (128 << 10) + 1]).unwrap();
    f.git(&["add", "--", "large", ":(glob)*%"]);
    let p = next(&f, &base, 3, "files");
    f.run(&publish(&p, "-"));
    let home = get(&f, "", 200);
    assert!(home.contains(r"\xff\x0a&lt;&amp;&quot;&#39; +%"));
    let query = format!("file={}&path=%FF%0A%3C%26%22%27%20%2B%25", p.tip);
    assert!(home.contains(&query.replace('&', "&amp;")));
    let file = get(&f, &query, 200);
    assert!(!file.contains("<script>"));
    assert!(file.contains("&lt;/script&gt;\n</code>"));
    assert!(get(&f, &format!("file={}&path=large", p.tip), 200).contains("128 KiB"));
    for (method, path, status) in [("GET", "/private", "404"), ("POST", "", "405")] {
        let r = cgi(&f, method, path, "").output().unwrap();
        if status == "405" {
            assert!(String::from_utf8_lossy(&r.stdout).contains("\r\nAllow: GET\r\n"));
        }
        assert!(
            r.status.success()
                && r.stdout
                    .starts_with(format!("Status: {status} ").as_bytes())
        );
    }
}

// Minimal loopback fixture for the installed Git HTTP helper.
fn over_http(f: &Fixture, args: impl FnOnce(&str) -> Vec<String>) {
    use std::net::TcpListener;
    use std::time::{Duration, Instant};
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    listener.set_nonblocking(true).unwrap();
    let url = format!("http://{}/project.git", listener.local_addr().unwrap());
    struct Client(std::process::Child);
    impl Drop for Client {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    let mut git = Client(
        git_command(f.scratch.path(), Path::new(""))
            .args(args(&url))
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap(),
    );
    let stop = Instant::now() + Duration::from_secs(25);
    loop {
        if let Some(status) = git.0.try_wait().unwrap() {
            assert!(status.success());
            return;
        }
        assert!(Instant::now() < stop, "HTTP fixture timeout");
        match listener.accept() {
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(5))
            }
            other => relay(f, other.unwrap().0),
        }
    }
}

fn relay(f: &Fixture, mut stream: std::net::TcpStream) {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::process::Stdio;
    let timeout = Some(std::time::Duration::from_secs(5));
    stream.set_read_timeout(timeout).unwrap();
    stream.set_write_timeout(timeout).unwrap();
    let mut reader = BufReader::new(&stream);
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut first = line.split_whitespace();
    let method = first.next().unwrap();
    let target = first.next().unwrap().strip_prefix("/project.git").unwrap();
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let mut size = 0;
    let mut content = String::new();
    let mut encoding = String::new();
    let mut protocol = String::new();
    loop {
        let mut header = String::new();
        assert!(reader.read_line(&mut header).unwrap() > 0);
        if header == "\r\n" {
            break;
        }
        if let Some((key, value)) = header.split_once(':') {
            if key.eq_ignore_ascii_case("content-length") {
                size = value.trim().parse::<usize>().unwrap();
            }
            if key.eq_ignore_ascii_case("git-protocol") {
                protocol = value.trim().to_owned();
            }
            if key.eq_ignore_ascii_case("content-encoding") {
                encoding = value.trim().to_owned();
            }
            if key.eq_ignore_ascii_case("content-type") {
                content = value.trim().to_owned();
            }
        }
    }
    assert!(size <= 64 * 1024);
    let mut body = vec![0; size];
    reader.read_exact(&mut body).unwrap();
    let headers = format!("CONTENT_TYPE\0{content}\0HTTP_GIT_PROTOCOL\0{protocol}\0HTTP_CONTENT_ENCODING\0{encoding}\0");
    let persistent = scgi(f, method, path, query, &headers, &body);
    let mut child = cgi(f, method, path, query)
        .env("CONTENT_TYPE", content)
        .env("HTTP_GIT_PROTOCOL", protocol)
        .env("HTTP_CONTENT_ENCODING", encoding)
        .env("CONTENT_LENGTH", size.to_string())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(&body).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    assert_eq!(persistent, result.stdout);
    let response = result.stdout.strip_prefix(b"Status: ").unwrap();
    if !response.starts_with(b"200 ") {
        eprintln!(
            "{} {:?} {}",
            line,
            String::from_utf8_lossy(&body),
            String::from_utf8_lossy(response)
        );
    }
    stream.write_all(b"HTTP/1.0 ").unwrap();
    stream.write_all(response).unwrap();
}

#[test]
#[ignore = "requires host Git HTTP client and loopback"]
fn smart_http_public_clone_and_fetch() {
    for format in ["sha1", "sha256"] {
        let (f, base) = start(format, "topic");
        let mut seed = 991u32;
        let bytes: Vec<u8> = (0..98000)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed >> 24) as u8
            })
            .collect();
        fs::write(f.scratch.join("data"), &bytes).unwrap();
        f.git(&["add", "data"]);
        for n in 0..36 {
            f.git(&["commit", "--allow-empty", "-m", &format!("seed {n}")]);
        }
        let p = next(&f, &base, 3, "first");
        f.run(&["init-public", "site"]);
        f.run(&publish(&p, "-"));
        let _handler = handler(&f);
        over_http(&f, |url| {
            vec!["clone".into(), "--bare".into(), url.into(), "buyer".into()]
        });
        assert_eq!(
            f.git(&["-C", "buyer", "show-ref"]),
            format!("{} {MAIN}", p.tip)
        );
        let later = next(&f, &p.tip, 5, "second");
        f.run(&publish(&later, &p.tip));
        let hidden = f.submit("pending");
        assert_eq!(
            git_bytes(&f.scratch.join("buyer"), &["show", "main:data"]),
            bytes
        );
        over_http(&f, |url| {
            vec![
                "-C".into(),
                "buyer".into(),
                "-c".into(),
                "protocol.version=2".into(),
                "fetch".into(),
                url.into(),
                format!("+{MAIN}:{MAIN}"),
            ]
        });
        assert_eq!(
            f.git(&["-C", "buyer", "show-ref"]),
            format!("{} {MAIN}", later.tip)
        );
        assert!(!git_output(
            &f.scratch.join("buyer"),
            &["cat-file", "-e", &hidden],
            Path::new("")
        )
        .status
        .success());
        f.git(&["-C", "buyer", "fsck", "--strict"]);
    }
}

#[test]
#[ignore = "requires host Git"]
fn reject_stale_wants_and_bound_http_requests() {
    use std::io::Write;
    use std::process::Stdio;
    let (f, a) = files("sha1");
    let post = |data: &[u8], size: usize, encoding: &str| {
        let mut cmd = cgi(&f, "POST", "/git-upload-pack", "");
        let mut child = cmd
            .env("HTTP_GIT_PROTOCOL", "version=2")
            .env("CONTENT_LENGTH", size.to_string())
            .env("HTTP_CONTENT_ENCODING", encoding)
            .env("CONTENT_TYPE", "application/x-git-upload-pack-request")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(e) = child.stdin.take().unwrap().write_all(data) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        let r = child.wait_with_output().unwrap();
        assert!(r.status.success());
        r.stdout
    };
    let body = b"0014command=ls-refs\n00010000";
    let mut gz = vec![31, 139, 8, 0, 0, 0, 0, 0, 0, 3, 1];
    let n = body.len() as u16;
    gz.extend(n.to_le_bytes());
    gz.extend((!n).to_le_bytes());
    gz.extend(body);
    gz.extend(0x57888450u32.to_le_bytes());
    gz.extend((body.len() as u32).to_le_bytes());
    let plain = post(body, body.len(), "");
    assert!(plain.starts_with(b"Status: 200 "));
    assert_eq!(post(&gz, gz.len(), "GZip"), plain);
    fs::write(f.scratch.join("padding"), vec![0; 16 << 20]).unwrap();
    let archive = git_bytes(
        f.scratch.path(),
        &["archive", "--format=tar.gz", "--add-file=padding", "HEAD"],
    );
    assert!(archive.len() < (16 << 20));
    assert!(matches!(
        td_inflate::decompress_gzip_checked(
            &td_alloc::Alloc::new(128),
            &archive,
            16 << 20,
            &mut Vec::new()
        ),
        Err(td_inflate::GzipError::Deflate(
            td_inflate::RawError::OutputLimit(_)
        ))
    ));
    assert!(post(&archive, archive.len(), "gzip").starts_with(b"Status: 400 "));
    for (size, coding) in [
        (body.len(), "gzip"),
        (body.len() + 1, ""),
        (body.len(), "unknown"),
        (1 << 25, ""),
    ] {
        let input = if size > 1024 {
            b"".as_slice()
        } else {
            body.as_slice()
        };
        assert!(post(input, size, coding).starts_with(b"Status: 400 "));
    }
    let ask = format!("0012command=fetch\n0001000eofs-delta\n0032want {}\n", a.tip);
    let have = format!("{ask}0032have {}\n0000", a.tip);
    let ack = post(have.as_bytes(), have.len(), "");
    assert!(ack.ends_with(b"NAK\n0000"), "{ack:?}");
    let done = format!("{ask}0009done\n0000");
    assert!(post(done.as_bytes(), done.len(), "").starts_with(b"Status: 200 "));
    let b = next(&f, &a.tip, 5, "advance");
    f.run(&publish(&b, &a.tip));
    let fetch = "0012command=fetch\n0001000eofs-delta\n";
    let common = format!("0032want {}\n0032have {}\n", b.tip, a.tip);
    let fallback = format!("{fetch}{common}0000");
    assert!(post(fallback.as_bytes(), fallback.len(), "").ends_with(b"NAK\n0000"));
    let full = format!("{fetch}{common}0009done\n0000");
    let complete = post(full.as_bytes(), full.len(), "");
    assert!(complete.starts_with(b"Status: 200 "));
    for end in ["", "0009done\n"] {
        let thin = format!("{fetch}000ethin-pack\n{common}{end}0000");
        let reply = post(thin.as_bytes(), thin.len(), "");
        assert!(reply.starts_with(b"Status: 200 "));
        assert!(reply.windows(4).any(|w| w == b"PACK"));
        if !end.is_empty() {
            assert!(reply.len() < complete.len());
            let file = f.scratch.join("site/b/snapshot.pack");
            let stored = fs::read(&file).unwrap();
            let mut damaged = stored.clone();
            *damaged.get_mut(stored.len() - 21).unwrap() ^= 1;
            fs::write(&file, damaged).unwrap();
            let err = post(thin.as_bytes(), thin.len(), "");
            assert!(err.starts_with(b"Status: 500 "));
            assert!(!err.windows(4).any(|w| w == b"PACK"));
            fs::write(file, stored).unwrap();
        }
        let ack = format!("ACK {}\n000aready\n0001", a.tip);
        assert_eq!(
            reply.windows(ack.len()).any(|w| w == ack.as_bytes()),
            end.is_empty()
        );
    }
    let stale = post(done.as_bytes(), done.len(), "");
    assert!(stale.starts_with(b"Status: 400 "));
    assert!(!stale.windows(4).any(|w| w == b"PACK"));
}

#[test]
#[ignore = "requires host Git"]
fn smart_routes_before_publication() {
    use std::io::Write;
    use std::process::Stdio;
    let (f, _) = start("sha1", "topic");
    f.run(&["init-public", "site"]);
    let info = "/info/refs";
    let service = "service=git-upload-pack";
    let rpc = "/git-upload-pack";
    let check = |cmd: &mut Command, status: &str| {
        let output = cmd.output().unwrap();
        assert!(output.status.success());
        let reply = String::from_utf8(output.stdout).unwrap();
        assert!(reply.starts_with(&format!("Status: {status} ")), "{reply}");
        reply
    };
    let v2 = "HTTP_GIT_PROTOCOL";
    check(&mut cgi(&f, "GET", info, service), "400");
    check(cgi(&f, "GET", info, service).env(v2, "version=0"), "400");
    check(cgi(&f, "GET", info, service).env(v2, "version=2"), "404");
    check(&mut cgi(&f, "GET", info, "service=git-receive-pack"), "404");
    assert!(check(&mut cgi(&f, "POST", info, service), "405").contains("Allow: GET\r\n"));
    assert!(check(&mut cgi(&f, "GET", rpc, ""), "405").contains("Allow: POST\r\n"));
    let media = "Application/X-Git-Upload-Pack-Request";
    let body = b"0014command=ls-refs\n0000";
    for (query, content, status) in [
        ("", "text/plain", "400"),
        ("x=1", media, "400"),
        ("", media, "404"),
    ] {
        let mut child = cgi(&f, "POST", rpc, query)
            .env(v2, "version=2")
            .env("CONTENT_TYPE", content)
            .env("CONTENT_LENGTH", body.len().to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        if let Err(e) = child.stdin.take().unwrap().write_all(body) {
            assert_eq!(e.kind(), std::io::ErrorKind::BrokenPipe);
        }
        let r = child.wait_with_output().unwrap();
        assert!(
            r.status.success()
                && r.stdout
                    .starts_with(format!("Status: {status} ").as_bytes())
        );
    }
}

struct Handler(std::process::Child);
impl Drop for Handler {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
fn handler(f: &Fixture) -> Handler {
    let run = f.scratch.join("web");
    td_fs::private_dir(&run).unwrap();
    let mut child = Handler(f.command(&["public-scgi", "site", "web"]).spawn().unwrap());
    for _ in 0..500 {
        assert!(child.0.try_wait().unwrap().is_none());
        if connect(f).is_ok() {
            return child;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    assert!(connect(f).is_ok(), "handler did not start");
    child
}

fn connect(f: &Fixture) -> std::io::Result<std::os::unix::net::UnixStream> {
    use std::os::{fd::AsRawFd, unix::net::UnixStream};
    let dir = fs::File::open(f.scratch.join("web"))?;
    UnixStream::connect(format!("/proc/self/fd/{}/public.sock", dir.as_raw_fd()))
}

fn scgi(f: &Fixture, method: &str, path: &str, query: &str, headers: &str, body: &[u8]) -> Vec<u8> {
    use std::io::{Read, Write};
    let mut client = connect(f).unwrap();
    client
        .set_read_timeout(Some(std::time::Duration::from_secs(5)))
        .unwrap();
    let head = format!("CONTENT_LENGTH\0{}\0SCGI\x001\0REQUEST_METHOD\0{method}\0PATH_INFO\0{path}\0QUERY_STRING\0{query}\0{headers}",body.len());
    write!(client, "{}:{head},", head.len()).unwrap();
    client.write_all(body).unwrap();
    let mut bytes = Vec::new();
    client.read_to_end(&mut bytes).unwrap();
    bytes
}

#[test]
#[ignore = "requires host Git"]
fn persistent_handler_pins_each_request() {
    let (f, p) = files("sha1");
    let _handler = handler(&f);
    assert!(!f
        .command(&["public-scgi", "site", "web"])
        .output()
        .unwrap()
        .status
        .success());
    let get = |query: &str| scgi(&f, "GET", "/", query, "", &[]);
    assert_eq!(get(""), cgi(&f, "GET", "/", "").output().unwrap().stdout);
    assert!(scgi(&f, "POST", "/", "", "", &vec![42; 512 * 1024]).starts_with(b"Status: 405"));
    assert!(scgi(&f, "POST", "/git-upload-pack", "", "", b"abc").starts_with(b"Status: 400"));
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| assert!(get("").starts_with(b"Status: 200")));
        }
    });
    let bad = scgi(&f, "GET", "/", "", "REQUEST_METHOD\0POST\0", &[]);
    assert!(bad.is_empty());
    assert!(scgi(&f, "GET", "/review", "", "", &[]).starts_with(b"Status: 404"));
    let later = next(&f, &p.tip, 5, "later");
    f.run(&publish(&later, &p.tip));
    assert!(get(&format!("tree={}", p.tip)).starts_with(b"Status: 409"));
    assert_eq!(get(""), cgi(&f, "GET", "/", "").output().unwrap().stdout);
}

#[test]
#[ignore = "requires host Git"]
fn public_runtime_ownership() {
    use std::os::unix::fs::{symlink, PermissionsExt};
    let (f, _) = files("sha1");
    let run = f.scratch.join("web");
    let socket = run.join("public.sock");
    let refuses = |site: &str, name: &str| {
        assert!(!f
            .command(&["public-scgi", site, name])
            .output()
            .unwrap()
            .status
            .success())
    };
    refuses("site", "web");
    td_fs::private_dir(&run).unwrap();
    refuses("missing", "web");
    refuses("site", "site");
    symlink(&run, f.scratch.join("link")).unwrap();
    refuses("site", "link");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o755)).unwrap();
    refuses("site", "web");
    fs::set_permissions(&run, fs::Permissions::from_mode(0o700)).unwrap();
    fs::write(&socket, b"keep").unwrap();
    refuses("site", "web");
    assert_eq!(fs::read(&socket).unwrap(), b"keep");
    fs::remove_file(&socket).unwrap();
    symlink("missing", &socket).unwrap();
    refuses("site", "web");
    assert!(socket.is_symlink());
    fs::remove_file(&socket).unwrap();
    drop(handler(&f));
    let _handler = handler(&f);
    assert!(scgi(&f, "GET", "/", "", "", &[]).starts_with(b"Status: 200"));
    assert_eq!(
        socket.metadata().unwrap().permissions().mode() & 0o777,
        0o600
    );
}
