//! Compare the two Git v2 servers through identical loopback HTTPS gateways.
use super::*;
use std::{
    io::{Read, Write},
    os::{
        fd::OwnedFd,
        unix::net::{UnixListener, UnixStream},
    },
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
};

#[path = "forge_link.rs"]
mod link;

fn git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.current_dir(dir)
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap())
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "protocol.version=2",
            "-c",
            "gc.auto=0",
            "-c",
            "maintenance.auto=false",
        ]);
    cmd
}

fn decode(encoding: &str, body: Vec<u8>) -> Vec<u8> {
    if encoding.eq_ignore_ascii_case("gzip") {
        let mut out = Vec::new();
        let admission = td_alloc::Alloc::UNLIMITED;
        crate::gzip::decompress_gzip_checked(&admission, &body, 16 << 20, &mut out).unwrap();
        out
    } else {
        assert!(encoding.is_empty() || encoding.eq_ignore_ascii_case("identity"));
        body
    }
}

#[test]
fn compressed_post() {
    let body = vec![
        31, 139, 8, 0, 0, 0, 0, 0, 0, 255, 1, 6, 0, 249, 255, 104, 101, 108, 108, 111, 10, 32, 48,
        58, 54, 6, 0, 0, 0,
    ];
    assert_eq!(decode("gzip", body), b"hello\n");
}

// Fixture adapter for Git builds that ship upload-pack without http-backend.
// The gateway always sends its fixed SCGI request profile.
fn stock(dir: &Path, mut stream: UnixStream) {
    stream.set_read_timeout(Some(WAIT)).unwrap();
    stream.set_write_timeout(Some(WAIT)).unwrap();
    let mut n = 0usize;
    let mut byte = [0];
    for _ in 0..6 {
        stream.read_exact(&mut byte).unwrap();
        if byte[0] == b':' {
            break;
        }
        assert!(byte[0].is_ascii_digit());
        n = n * 10 + usize::from(byte[0] - b'0');
        assert!(n <= 16384);
    }
    assert_eq!(byte[0], b':');
    let mut data = vec![0; n + 1];
    stream.read_exact(&mut data).unwrap();
    assert_eq!(data[n], b',');
    let fields: Vec<_> = std::str::from_utf8(&data[..n])
        .unwrap()
        .split_terminator('\0')
        .collect();
    let field = |key: &str| {
        fields
            .as_chunks::<2>()
            .0
            .iter()
            .find(|p| p[0] == key)
            .unwrap()[1]
    };
    let len = field("CONTENT_LENGTH").parse::<usize>().unwrap();
    assert!(len <= 16 << 20);
    if field("PATH_INFO") == "/" {
        // The gateway probes its handler once for readiness.
        stream
            .write_all(b"Status: 404 Not Found\r\nContent-Length: 0\r\n\r\n")
            .unwrap();
        return;
    }
    assert_eq!(field("HTTP_GIT_PROTOCOL"), "version=2");
    let mut body = vec![0; len];
    stream.read_exact(&mut body).unwrap();
    let body = decode(field("HTTP_CONTENT_ENCODING"), body);
    let mut cmd = git(dir);
    cmd.env("GIT_PROTOCOL", "version=2")
        .args(["upload-pack", "--stateless-rpc"]);
    let (suffix, header) = match (
        field("REQUEST_METHOD"),
        field("PATH_INFO"),
        field("QUERY_STRING"),
    ) {
        ("GET", "/info/refs", "service=git-upload-pack") if len == 0 => {
            cmd.arg("--advertise-refs");
            ("advertisement", "001e# service=git-upload-pack\n0000")
        }
        ("POST", "/git-upload-pack", "") if len > 0 => ("result", ""),
        other => panic!("unexpected Git request {other:?}"),
    };
    write!(stream,"Status: 200 OK\r\nCache-Control: no-store\r\nContent-Type: application/x-git-upload-pack-{suffix}\r\n\r\n{header}").unwrap();
    let mut child = Service(
        cmd.arg("buyer")
            .stdin(Stdio::piped())
            .stdout(Stdio::from(OwnedFd::from(stream)))
            .spawn()
            .unwrap(),
    );
    child.0.stdin.take().unwrap().write_all(&body).unwrap();
    assert!(child.0.wait().unwrap().success());
}

struct Stop<'a>(&'a Path, &'a AtomicBool);
impl Drop for Stop<'_> {
    fn drop(&mut self) {
        self.1.store(true, Ordering::Release);
        let _ = UnixStream::connect(self.0);
    }
}

fn batch(
    dir: &Path,
    host: &Host,
    tip: &str,
    clients: usize,
    clone: bool,
    via: Option<u16>,
) -> Duration {
    let tmp = td_fs::TempDir::new_in(dir, "batch").unwrap();
    let url = format!("https://localhost:{}/", via.unwrap_or(host.tls.port()));
    let readers: Vec<_> = (0..clients).map(|n| tmp.join(n.to_string())).collect();
    let mut commands = Vec::new();
    for reader in &readers {
        let mut cmd = git(dir);
        cmd.env("GIT_SSL_CAINFO", &host.ca);
        if clone {
            cmd.args([
                "clone",
                "--quiet",
                "--bare",
                "--single-branch",
                "--no-tags",
                &url,
            ])
            .arg(reader);
        } else {
            run(git(dir)
                .args(["clone", "--bare", "--local", "seed"])
                .arg(reader));
            assert!(!git(reader)
                .args(["cat-file", "-e", tip])
                .output()
                .unwrap()
                .status
                .success());
            cmd.arg("-C").arg(reader).args([
                "fetch",
                "--quiet",
                "--no-tags",
                &url,
                &format!("+{MAIN}:{MAIN}"),
            ]);
        }
        commands.push(cmd);
    }
    let elapsed = thread::scope(|scope| {
        // Dropping the senders cancels waiting readers if a later spawn fails.
        let mut starts = Vec::new();
        let jobs: Vec<_> = commands
            .into_iter()
            .map(|mut command| {
                let (start, ready) = mpsc::sync_channel(1);
                starts.push(start);
                scope.spawn(move || {
                    if ready.recv().is_ok() {
                        run(&mut command);
                    }
                })
            })
            .collect();
        let t = Instant::now();
        for start in starts {
            start.send(()).unwrap();
        }
        for job in jobs {
            job.join().unwrap();
        }
        t.elapsed()
    });
    for reader in readers {
        assert_eq!(run(git(&reader).arg("show-ref")), format!("{tip} {MAIN}"));
        assert_eq!(run(git(&reader).args(["symbolic-ref", "HEAD"])), MAIN);
        run(git(&reader).args(["fsck", "--connectivity-only", "--no-dangling"]));
    }
    elapsed
}

fn count(name: &str, default: usize, max: usize) -> usize {
    let value = std::env::var(name).map_or(default, |s| s.parse().unwrap());
    assert!((1..=max).contains(&value));
    value
}

pub(super) fn extend(dir: &Path, git: impl Fn(&[&str]) -> String) {
    const FILES: &str = "forge-benchmark-data";
    let size = std::env::var("TD_FORGE_BENCH_EXTRA_MIB").map_or(0, |s| s.parse::<u32>().unwrap());
    if size == 0 {
        return;
    }
    assert!(size <= 192);
    assert!(git(&["ls-tree", "HEAD", "--", FILES]).is_empty());
    let data = dir.join(FILES);
    fs::create_dir(&data).unwrap();
    // Reproducible, poorly compressible blobs keep pack size near the requested size.
    let mut seed = 42_u64;
    let mut block = vec![0; 1 << 20];
    for n in 0..size {
        for word in block.as_chunks_mut::<8>().0 {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            word.copy_from_slice(&seed.to_le_bytes());
        }
        fs::write(data.join(n.to_string()), &block).unwrap();
    }
    git(&["add", "--force", "--", FILES]);
    git(&["commit", "-m", "Extend disposable input"]);
    println!("added_mib={size}");
}

struct Endpoint {
    host: Host,
    relay: Option<(TcpListener, Duration)>,
    _service: Service,
}

impl Endpoint {
    fn start(host: &Host, socket: &Path, delay: Option<Duration>) -> Self {
        let mut host = host.clone();
        let relay = delay.map(|rtt| {
            // Preserve the exact authority in the encrypted Host header.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            host.tls = SocketAddr::from(([127, 0, 0, 2], listener.local_addr().unwrap().port()));
            (listener, rtt)
        });
        let service = host.gateway(socket);
        Self {
            host,
            relay,
            _service: service,
        }
    }

    fn measure(&self, dir: &Path, tip: &str, clients: usize, clone: bool) -> Duration {
        let run = |port| batch(dir, &self.host, tip, clients, clone, port);
        if let Some((listener, rtt)) = &self.relay {
            let (time, traffic) = link::via(listener, self.host.tls, *rtt, |port| run(Some(port)));
            traffic.report(time);
            time
        } else {
            run(None)
        }
    }
}

pub(super) fn compare(dir: &Path, public: &Host, site: &Path, tip: &str) {
    let clients = count("TD_FORGE_BENCH_CLIENTS", 2, 2);
    let rounds = count("TD_FORGE_BENCH_ROUNDS", 3, 31);
    assert_eq!(rounds % 2, 1);
    let path = dir.join("stock.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let root = dir.join("stock");
    td_fs::private_dir(&root).unwrap();
    let retail = Host::new(&root, "localhost");
    println!(
        "{} clients={clients} rounds={rounds} tip={tip}",
        run(git(dir).arg("--version"))
    );
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            for client in listener.incoming() {
                let stream = client.unwrap();
                if stop.load(Ordering::Acquire) {
                    break;
                }
                scope.spawn(move || stock(dir, stream));
            }
        });
        let _stop = Stop(&path, &stop);
        let rtts = std::env::var("TD_FORGE_BENCH_RTT_MS").ok();
        for (index, raw) in rtts.as_deref().unwrap_or("direct").split(',').enumerate() {
            assert!(index < 4);
            let rtt = if raw == "direct" {
                None
            } else {
                let ms: u64 = raw.parse().unwrap();
                assert!(ms <= 500);
                Some(Duration::from_millis(ms))
            };
            let endpoints = [
                Endpoint::start(&retail, &path, rtt),
                Endpoint::start(public, site, rtt),
            ];
            println!("rtt_ms={raw}");
            for (op, clone) in [("clone", true), ("fetch", false)] {
                let mut samples = [Vec::new(), Vec::new()];
                for i in 0..rounds {
                    for n in [i % 2, 1 - i % 2] {
                        let ms =
                            endpoints[n].measure(dir, tip, clients, clone).as_secs_f64() * 1000.;
                        println!("{op} {} rtt_ms={raw} batch_ms={ms:.3}", ["git", "forge"][n]);
                        samples[n].push(ms);
                    }
                }
                let [git, forge] = samples.map(|mut values| {
                    values.sort_by(f64::total_cmp);
                    values[rounds / 2]
                });
                println!(
                    "{op} rtt_ms={raw} median_batch_ms git={git:.3} forge={forge:.3} forge/git={:.2}x",
                    forge / git
                );
            }
        }
    });
}

#[test]
#[ignore = "requires release binaries and a trusted local history"]
fn compare_https() {
    let Ok(source) = std::env::var("TD_FORGE_BENCH_REPO") else {
        return;
    };
    assert!(
        std::env::var_os("TD_FORGE_HTTPS_SHARED").is_none(),
        "use the direct HTTPS gateway on both sides"
    );
    let path = Path::new(&source);
    assert!(path.is_absolute() && path.is_dir());
    let format = run(git(path).args(["rev-parse", "--show-object-format"]));
    exercise(&format, Some(&source));
}
