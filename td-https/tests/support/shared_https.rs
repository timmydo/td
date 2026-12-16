//! Issue both names against one loopback address. Each gateway answers
//! the issuer from its own resumed order, then serves its issued pair.
use super::*;
use std::io::{Read, Write};

pub(super) fn pair(dir: &Path, public: &mut Host, review: &mut Host) -> Service {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_td-https"));
    review.http = public.http;
    review.tls = public.tls;
    cmd.env_clear()
        .arg("--route")
        .args([public.http.to_string(), public.tls.to_string()]);
    for (host, name) in [(&mut *public, "p"), (review, "r")] {
        let path = dir.join(name);
        td_fs::private_dir(&path).unwrap();
        cmd.arg(host.origin).arg(&path);
        host.route = Some(path);
    }
    service(&mut cmd, || TcpStream::connect(public.tls).is_ok())
}

fn exchange(address: SocketAddr, message: &[u8]) -> Option<String> {
    let mut client = TcpStream::connect_timeout(&address, WAIT).ok()?;
    client
        .set_read_timeout(Some(Duration::from_secs(8)))
        .unwrap();
    client.write_all(message).ok()?;
    let mut bytes = String::new();
    client.take(4096).read_to_string(&mut bytes).ok()?;
    Some(bytes)
}

struct Resume<'a> {
    host: &'a Host,
    store: &'a mut Store,
    server: Option<Service>,
}
impl Persistence for Resume<'_> {
    fn save(&mut self, state: &State, pair: Option<(&[u8], &[u8])>) -> Result<(), Error> {
        self.store.save(state, pair)?;
        if pair.is_some() || (!state.token.is_empty() && self.server.is_none()) {
            drop(self.server.take());
            let mut checkpoint = State::decode(&state.encode())?;
            // The issuer drives advancement in this process. Keep the
            // child offline while serving its saved challenge or pair.
            checkpoint.next_ms = 2051222400000;
            self.host.install(&checkpoint, pair);
            if pair.is_none() {
                let mut cmd = self.host.command(Path::new("/missing.sock"));
                let req = format!("GET / HTTP/1.1\r\nHost: {}:80\r\n\r\n", self.host.origin);
                self.server = Some(service(&mut cmd, || {
                    exchange(self.host.http, req.as_bytes())
                        .is_some_and(|s| s.starts_with("HTTP/1.1 404"))
                }));
            }
        }
        Ok(())
    }
}

fn issue_through(host: &Host) -> Service {
    let (mut settings, mut state, mut store, mut ca) = setup();
    settings.names = vec![host.origin.into()];
    ca.host = host.origin;
    ca.issued = issue_for(&state, host.origin);
    ca.challenge_address = Some(host.http);
    let mut persistence = Resume {
        host,
        store: &mut store,
        server: None,
    };
    let mut time = NOW;
    for _ in 0..8 {
        acme::order::advance(&settings, &mut state, &mut ca, &mut persistence, time).unwrap();
        if state.expires_ms > 0 {
            break;
        }
        time = time.max(state.next_ms);
    }
    assert!(ca.saved.lock().unwrap().acknowledged && state.expires_ms > 0);
    drop(persistence);
    host.gateway(Path::new("/missing.sock"))
}

#[test]
fn shared_origin_issuance_isolation_and_refusal() {
    let dir = td_fs::TempDir::new("https").unwrap();
    let mut public = Host::unissued(dir.path(), "forge.example.test");
    let mut review = Host::unissued(dir.path(), REVIEW);
    let _router = pair(dir.path(), &mut public, &mut review);
    let (gateway, _review) = std::thread::scope(|scope| {
        let other = scope.spawn(|| issue_through(&review));
        (issue_through(&public), other.join().unwrap())
    });
    let line = "GET / HTTP/1.1\r\nHost: ";
    for (host, other) in [(&public, &review), (&review, &public)] {
        assert!(host
            .try_http(line, "", "")
            .unwrap()
            .starts_with("HTTP/1.1 502"));
        assert!(host
            .request(other.origin, line, "", "")
            .unwrap()
            .starts_with("HTTP/1.1 400"));
        let request = format!(
            "GET / HTTP/1.1\r\nHOST: {}:80\r\n\r\n",
            host.origin.to_ascii_uppercase()
        );
        assert!(exchange(host.http, request.as_bytes())
            .unwrap()
            .starts_with("HTTP/1.1 404"));
    }
    for bad in [
        "elsewhere.test",
        "review.example.test:443",
        "review.example.test\r\nHost: forge.example.test",
        "review.example.test\r\nHost : forge.example.test",
    ] {
        let request = format!("GET / HTTP/1.1\r\nHost: {bad}\r\n\r\n");
        assert!(exchange(public.http, request.as_bytes())
            .unwrap_or_default()
            .is_empty());
    }
    assert!(
        exchange(public.tls, b"\x16\x03\x03\x00\x04\x01\x00\x00\x00")
            .unwrap_or_default()
            .is_empty()
    );
    let mut unknown = Host::new(dir.path(), "other.example.test");
    unknown.tls = public.tls;
    assert!(unknown.try_http(line, "", "").is_none());
    let original = public.ca.clone();
    public.ca = review.ca.clone();
    assert!(public.try_http(line, "", "").is_none());
    public.ca = original;
    drop(gateway);
    assert!(public.try_http(line, "", "").is_none());
    assert!(review
        .try_http(line, "", "")
        .unwrap()
        .starts_with("HTTP/1.1 502"));
}
