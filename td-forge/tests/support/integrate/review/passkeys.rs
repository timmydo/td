use super::*;
use td_primitives::ec::p256::SecretKey;
use td_primitives::sha::{Digest, Sha256};

const RENAMED: &str = "code.example.org";

/// A handler's passkey store on a memory filesystem. Its synced
/// replacements, and the sync of its parent at the handler's start, then
/// wait on no loaded host's disk writeback, which can hold one past the
/// five seconds an operator command waits for the handler's reply, or
/// past the start `configured` waits for.
struct Store(TempDir);

impl Store {
    fn new() -> Self {
        Self(TempDir::new_in(Path::new("/dev/shm"), "forge-passkeys").unwrap())
    }

    fn options(&self) -> [&str; 2] {
        ["--passkeys", self.0.to_str().unwrap()]
    }
}

fn b64(bytes: &[u8]) -> String {
    td_encoding::base64(bytes)
        .trim_end_matches('=')
        .replace('+', "-")
        .replace('/', "_")
}

fn attribute(page: &str, name: &str) -> Vec<u8> {
    let value = page
        .split_once(&format!("data-{name}=\""))
        .unwrap()
        .1
        .split_once('"')
        .unwrap()
        .0;
    td_encoding::from_base64(value).unwrap()
}

fn prompt(fd: &fs::File, action: &str) -> String {
    prompt_at(fd, HOST, action)
}

fn prompt_at(fd: &fs::File, host: &str, action: &str) -> String {
    let page = visit_at(fd, host, "", "", &format!("passkey={action}"), host, 200);
    let script = page
        .split_once("<script>")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    let digest = td_encoding::base64(&Sha256::digest(script.as_bytes()));
    assert!(page.contains(&format!("script-src 'sha256-{digest}'")));
    assert!(script.contains("userVerification = \"required\""));
    assert!(page.contains("Max-Age=300\r\n"));
    assert_eq!(attribute(&page, "challenge").len(), 32);
    page
}

fn client(page: &str, op: &str) -> String {
    client_at(page, op, HOST)
}

fn client_at(page: &str, op: &str, host: &str) -> String {
    let challenge = b64(&attribute(page, "challenge"));
    format!(
        r#"{{"type":"webauthn.{op}","challenge":"{challenge}","origin":"https://{host}","crossOrigin":false,"extra":true}}"#
    )
}

fn authenticator(flags: u8, count: u32) -> Vec<u8> {
    authenticator_at(HOST, flags, count)
}

fn authenticator_at(host: &str, flags: u8, count: u32) -> Vec<u8> {
    let mut auth = Sha256::digest(host.as_bytes()).to_vec();
    auth.push(flags);
    auth.extend_from_slice(&count.to_be_bytes());
    auth
}

struct Key {
    host: &'static str,
    secret: SecretKey,
    handle: Vec<u8>,
    id: Vec<u8>,
    waiting: String,
    form: String,
}

impl Key {
    fn propose(fd: &fs::File, number: u8) -> (Self, String) {
        Self::propose_using(fd, number, "td-forge register-passkey RUN ")
    }

    fn propose_using(fd: &fs::File, number: u8, command: &str) -> (Self, String) {
        Self::propose_at(fd, HOST, number, command)
    }

    fn propose_at(fd: &fs::File, host: &'static str, number: u8, command: &str) -> (Self, String) {
        let page = prompt_at(fd, host, "register");
        let handle = attribute(&page, "handle");
        let secret = SecretKey::generate().unwrap();
        let id = vec![number; if number == 2 { 320 } else { 64 }];
        let mut auth = authenticator_at(host, 0xcd, 0);
        auth.extend_from_slice(&[0; 16]);
        auth.extend_from_slice(&(id.len() as u16).to_be_bytes());
        auth.extend_from_slice(&id);
        let public = secret.public_key().unwrap();
        auth.extend_from_slice(&[0xa5, 1, 2, 3, 0x26, 0x20, 1, 0x21, 0x58, 32]);
        auth.extend_from_slice(public.get(1..33).unwrap());
        auth.extend_from_slice(&[0x22, 0x58, 32]);
        auth.extend_from_slice(public.get(33..).unwrap());
        auth.extend_from_slice(b"\xa1\x6bcredProtect\x02");
        let form = format!(
            "passkey={}.{}",
            b64(client_at(&page, "create", host).as_bytes()),
            b64(&auth)
        );
        let proposal = visit_at(fd, host, "", cookie(&page), &form, host, 200);
        assert!(!proposal.contains("Set-Cookie") && !proposal.contains("<script>"));
        let code = proposal
            .split_once(command)
            .unwrap()
            .1
            .split_once('<')
            .unwrap()
            .0;
        assert_eq!(code.len(), 32);
        visit_at(fd, host, "", cookie(&page), "", host, 401);
        assert!(proposal.contains(&form.replacen('=', "\" value=\"", 1)));
        let key = Self {
            host,
            secret,
            handle,
            id,
            waiting: cookie(&page).to_owned(),
            form,
        };
        assert!(key.finish(fd, 200).contains(code));
        (key, code.to_owned())
    }

    /// Sends the proposal again, as its page does after the approval.
    fn finish(&self, fd: &fs::File, status: u16) -> String {
        visit_at(
            fd,
            self.host,
            "",
            &self.waiting,
            &self.form,
            self.host,
            status,
        )
    }

    fn enroll(&self, f: &Fixture, fd: &fs::File, code: &str) {
        f.run(&["register-passkey", "gateway", code]);
        let done = self.finish(fd, 200);
        assert!(done.contains("Passkey registered") && done.contains("Max-Age=0\r\n"));
    }

    fn assertion(&self, json: &str, auth: &[u8]) -> String {
        let mut message = auth.to_vec();
        message.extend_from_slice(&Sha256::digest(json.as_bytes()));
        let sig = self.secret.sign_sha256(&message).unwrap();
        format!(
            "passkey={}.{}.{}.{}.{}",
            b64(json.as_bytes()),
            b64(auth),
            b64(&self.id),
            b64(&self.handle),
            b64(&sig)
        )
    }

    fn login(&self, fd: &fs::File, count: u32, status: u16) -> String {
        self.login_at(fd, self.host, count, status)
    }

    /// Signs in at `host` with the key made for its own host.
    fn login_at(&self, fd: &fs::File, host: &str, count: u32, status: u16) -> String {
        let page = prompt_at(fd, host, "signin");
        let mut auth = authenticator_at(self.host, 0x9d, count);
        auth.extend_from_slice(b"\xa1\x6bcredProtect\x02");
        let form = self.assertion(&client_at(&page, "get", self.host), &auth);
        let reply = visit_at(fd, host, "", cookie(&page), &form, host, status);
        visit_at(fd, host, "", cookie(&page), &form, host, 403);
        if status == 200 {
            assert!(reply.contains("Max-Age=86400\r\n"));
            assert_ne!(cookie(&reply), cookie(&page));
            let queue = visit_at(fd, host, "", cookie(&reply), "", host, 200);
            assert!(
                queue.contains(USER)
                    && !queue.contains("script-src")
                    && !queue.contains("<script>")
            );
            return cookie(&reply).to_owned();
        }
        assert!(!reply.contains("Set-Cookie"));
        String::new()
    }
}

#[test]
#[ignore = "requires host Git"]
fn console_only_reaches_configured_devboxes_from_a_paired_browser() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let (_service, fd) = configured(&f, USER, &store.options());
    let session = pair(&f, &fd);
    let get = || visit(&fd, "console", &session, "", HOST, 200);
    assert!(get().contains("No devboxes configured"));
    let config = store.0.join("devboxes");
    fs::write(&config, format!("{HOST}\nlab tester 127.0.0.1 2222\n")).unwrap();
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(get().contains("Cannot read"));
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let denied = visit(&fd, "console", "", "", HOST, 401);
    assert!(!denied.contains("data-box") && !denied.contains("connect-src"));
    let queue = visit(&fd, "", &session, "", HOST, 200);
    assert!(queue.contains("?devboxes") && !queue.contains("connect-src"));
    // The page of the machines leads there, and lists what is set up for it.
    let machines = || visit(&fd, "devboxes", &session, "", HOST, 200);
    let page = machines();
    assert!(page.contains(r#"<a href="?console">"#), "{page}");
    assert!(page.contains("<h2><bdi>lab</bdi></h2><p>Nothing there reports"));
    assert!(!page.contains("connect-src") && !page.contains("127.0.0.1"));
    visit(&fd, "devboxes", "", "", HOST, 401);
    fs::set_permissions(&config, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(machines().contains("Cannot read its list of machines"));
    fs::set_permissions(&config, fs::Permissions::from_mode(0o600)).unwrap();
    let page = get();
    assert!(page.contains("data-box=\"lab\"") && !page.contains("127.0.0.1"));
    let (key, code) = Key::propose(&fd, 1);
    key.enroll(&f, &fd, &code);
    let passkey = key.login(&fd, 1, 200);
    assert_eq!(visit(&fd, "console", &passkey, "", HOST, 200), page);
    let script = page
        .split_once("<script>")
        .unwrap()
        .1
        .split_once("</script>")
        .unwrap()
        .0;
    let digest = td_encoding::base64(&Sha256::digest(script.as_bytes()));
    assert!(page.contains(&format!("connect-src 'self'; script-src 'sha256-{digest}'")));
    visit(&fd, "", "", "console=open.lab.0100", HOST, 401);
    visit(
        &fd,
        "",
        &session,
        "console=open.lab.0100",
        "wrong.test",
        403,
    );
    visit(&fd, "", &session, "console=open.other.0100", HOST, 409);
    visit(&fd, "", &session, "console=open.lab.0153", HOST, 409);
}

#[test]
#[ignore = "requires host Git"]
fn a_new_host_revokes_the_old_hosts_passkeys_and_sessions() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let (service, fd) = configured(&f, USER, &store.options());
    let (key, code) = Key::propose(&fd, 1);
    key.enroll(&f, &fd, &code);
    let session = key.login(&fd, 1, 200);
    let paired = pair(&f, &fd);
    let record = store.0.join("host");
    assert_eq!(fs::read_to_string(&record).unwrap(), HOST);
    // A restart for the same host keeps them.
    drop(service);
    let (service, fd) = configured(&f, USER, &store.options());
    key.login(&fd, 2, 200);
    // The renamed origin's handler starts with neither.
    drop(service);
    let (service, fd) = configured_at(&f, RENAMED, USER, &store.options());
    assert_eq!(fs::read_to_string(&record).unwrap(), RENAMED);
    for cookie in [&session, &paired] {
        visit_at(&fd, RENAMED, "", cookie, "", RENAMED, 401);
    }
    key.login_at(&fd, RENAMED, 3, 403);
    let (renamed, code) = Key::propose_at(&fd, RENAMED, 2, "td-forge register-passkey RUN ");
    renamed.enroll(&f, &fd, &code);
    renamed.login(&fd, 1, 200);
    // Renaming back does not restore the first host's key.
    drop(service);
    let (service, fd) = configured(&f, USER, &store.options());
    key.login(&fd, 4, 403);
    renamed.login_at(&fd, HOST, 2, 403);
    // A crash between the reset and the record repeats the reset.
    td_fs::replace(&record, RENAMED.as_bytes(), 0o600).unwrap();
    let (key, code) = Key::propose(&fd, 3);
    key.enroll(&f, &fd, &code);
    drop(service);
    let (_service, fd) = configured(&f, USER, &store.options());
    key.login(&fd, 1, 403);
}

#[test]
#[ignore = "requires host Git"]
fn private_inventory_shows_only_registered_fingerprints() {
    let (f, _) = start("sha1", "split");
    let store = Store::new();
    let (_service, fd) = configured(&f, USER, &store.options());
    let session = pair(&f, &fd);
    let keys = || visit(&fd, "keys", &session, "", HOST, 200);
    assert!(visit(&fd, "", &session, "", HOST, 200).contains("href=\"?keys\""));
    assert!(!visit(&fd, "keys", "", "", HOST, 401).contains("Review passkeys"));
    visit(&fd, "keys", &session, "pair=logout", HOST, 400);
    let (key, code) = Key::propose(&fd, 1);
    assert!(keys().contains("No registered passkeys"));
    f.run(&["register-passkey", "gateway", &code]);
    assert!(keys().contains("No registered passkeys"));
    key.finish(&fd, 200);
    let inventory = keys();
    let point = key.secret.public_key().unwrap();
    let digest = td_encoding::base64(&Sha256::digest(&point));
    assert!(inventory.contains(&format!("SHA256:{}", digest.trim_end_matches('='))));
    for value in [b64(&key.id), b64(&key.handle), b64(&point), code] {
        assert!(!inventory.contains(&value));
    }
    assert!(!inventory.contains("SSH operators"));
    assert!(
        inventory.contains("td-forge register-passkey RUN CODE")
            && inventory.contains("cancel pending requests")
    );
    f.run(&["revoke-passkeys", "gateway"]);
    visit(&fd, "keys", &session, "", HOST, 401);
    assert!(visit(&fd, "keys", &pair(&f, &fd), "", HOST, 200).contains("No registered passkeys"));
}

#[test]
#[ignore = "requires host Git"]
fn appliance_approval_uses_the_configured_review_host() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let [passkeys, dir] = store.options();
    let (_service, fd) = configured(&f, USER, &[passkeys, dir, "--appliance-keys"]);
    let page = visit(&fd, "", "", "pair=start", HOST, 200);
    let code = page
        .split_once("<code>ssh td-git@review.example.org pair-review ")
        .unwrap()
        .1
        .split_once("</code>")
        .unwrap()
        .0;
    f.run(&["pair-review", "gateway", code]);
    let (key, code) = Key::propose_using(
        &fd,
        1,
        "<code>ssh td-git@review.example.org register-passkey ",
    );
    key.enroll(&f, &fd, &code);
}

/// More strangers than any table ever held start signing in, some offering
/// a key of their own. None of them takes the owner's place.
#[test]
#[ignore = "requires host Git"]
fn strangers_cannot_keep_the_owner_out() {
    let (f, _) = start("sha1", "split");
    let store = Store::new();
    let (_service, fd) = configured(&f, USER, &store.options());
    let flood = || {
        for number in 0..80 {
            visit(&fd, "", "", "pair=start", HOST, 200);
            prompt(&fd, "signin");
            if number >= 70 {
                Key::propose(&fd, number);
            }
        }
    };
    flood();
    let (key, code) = Key::propose(&fd, 1);
    flood();
    key.enroll(&f, &fd, &code);
    flood();
    let session = key.login(&fd, 1, 200);
    let paired = pair(&f, &fd);
    flood();
    for cookie in [&session, &paired] {
        visit(&fd, "", cookie, "", HOST, 200);
    }
}

/// What a waiting browser holds serves its own ceremony, in its own
/// browser, until the handler's key changes.
#[test]
#[ignore = "requires host Git"]
fn a_waiting_cookie_serves_one_purpose_and_one_handler() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let (service, fd) = configured(&f, USER, &store.options());
    let (key, code) = Key::propose(&fd, 1);
    let (other, _) = Key::propose(&fd, 2);
    f.run(&["register-passkey", "gateway", &code]);
    // The approval names one key in one browser.
    visit(&fd, "", &other.waiting, &key.form, HOST, 403);
    visit(&fd, "", &key.waiting, &other.form, HOST, 403);
    visit(&fd, "", "", &key.form, HOST, 403);
    assert!(other.finish(&fd, 200).contains("Approve this passkey"));
    visit(&fd, "", &key.waiting, "pair=claim", HOST, 403);
    key.finish(&fd, 200);
    key.finish(&fd, 403);
    let begin = || {
        let page = prompt(&fd, "signin");
        let form = key.assertion(&client(&page, "get"), &authenticator(0x0d, 0));
        (cookie(&page).to_owned(), form)
    };
    let (waiting, form) = begin();
    visit(&fd, "", &waiting, "", HOST, 401);
    visit(&fd, "", &waiting, "pair=claim", HOST, 403);
    // A counter of zero never advances: only the memory of the answered
    // challenge refuses it the second time, signed out or not.
    let session = visit(&fd, "", &waiting, &form, HOST, 200);
    visit(&fd, "", cookie(&session), "pair=logout", HOST, 200);
    visit(&fd, "", &waiting, &form, HOST, 403);
    let (waiting, form) = begin();
    f.run(&["revoke-review", "gateway"]);
    visit(&fd, "", &waiting, &form, HOST, 403);
    other.finish(&fd, 403);
    let (waiting, form) = begin();
    drop(service);
    let (_service, fd) = configured(&f, USER, &store.options());
    visit(&fd, "", &waiting, &form, HOST, 403);
}

#[test]
#[ignore = "requires host Git"]
fn operator_enrolls_and_resets_passkeys() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let (service, fd) = configured(&f, USER, &store.options());
    let start = visit(&fd, "", "", "", HOST, 401);
    assert!(
        start.contains("Get pairing code")
            && start.contains("Use a passkey")
            && !start.contains("script-src")
    );
    visit(&fd, "", "", "passkey=register", "other.example", 403);
    visit(&fd, "bad", "", "passkey=signin", HOST, 400);
    let (key, code) = Key::propose(&fd, 1);
    let approve = ["register-passkey", "gateway", &code];
    f.reject(&["pair-review", "gateway", &code]);
    f.reject(&["register-passkey", "gateway", "abc"]);
    key.login(&fd, 0, 403);
    assert!(!store.0.join("credentials").exists());
    f.run(&approve);
    f.reject(&approve);
    assert!(!store.0.join("credentials").exists());
    key.finish(&fd, 200);
    f.reject(&approve);
    let file = store.0.join("credentials");
    assert_eq!(
        file.metadata().unwrap().permissions().mode() & 0o7777,
        0o600
    );
    let session = key.login(&fd, 0, 200);
    visit(&fd, "", &session, "pair=logout", HOST, 200);
    visit(&fd, "", &session, "", HOST, 401);
    let (other, code) = Key::propose(&fd, 2);
    other.enroll(&f, &fd, &code);
    let session = other.login(&fd, 1, 200);
    f.run(&["revoke-review", "gateway"]);
    visit(&fd, "", &session, "", HOST, 401);
    let session = key.login(&fd, 1, 200);
    drop(service);
    let (service, fd) = configured(&f, "bob", &store.options());
    key.login(&fd, 2, 403);
    drop(service);
    let (_service, fd) = configured(&f, USER, &store.options());
    visit(&fd, "", &session, "", HOST, 401);
    key.login(&fd, 1, 403);
    let (duplicate, duplicate_code) = Key::propose(&fd, 1);
    f.run(&["register-passkey", "gateway", &duplicate_code]);
    duplicate.finish(&fd, 403);
    duplicate.login(&fd, 2, 403);
    let session = other.login(&fd, 2, 200);
    let paired = pair(&f, &fd);
    let (late, proposal) = Key::propose(&fd, 3);
    f.run(&["revoke-passkeys", "gateway"]);
    f.run(&["register-passkey", "gateway", &proposal]);
    late.finish(&fd, 403);
    visit(&fd, "", &session, "", HOST, 401);
    visit(&fd, "", &paired, "", HOST, 401);
    key.login(&fd, 3, 403);
    other.login(&fd, 3, 403);
    pair(&f, &fd);
}

/// An answer sent again is refused before it can put back what the key
/// reported then.
#[test]
#[ignore = "requires host Git"]
fn a_replayed_answer_changes_no_stored_key() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let (_service, fd) = configured(&f, USER, &store.options());
    let (key, code) = Key::propose(&fd, 1);
    key.enroll(&f, &fd, &code);
    let stored = || fs::read(store.0.join("credentials")).unwrap();
    let begin = |flags| {
        let page = prompt(&fd, "signin");
        let form = key.assertion(&client(&page, "get"), &authenticator(flags, 0));
        (cookie(&page).to_owned(), form)
    };
    let (waiting, form) = begin(0x0d);
    visit(&fd, "", &waiting, &form, HOST, 200);
    let before = stored();
    let (later, backed_up) = begin(0x1d);
    visit(&fd, "", &later, &backed_up, HOST, 200);
    let after = stored();
    assert_ne!(after, before);
    visit(&fd, "", &waiting, &form, HOST, 403);
    assert_eq!(stored(), after);
}

#[test]
#[ignore = "requires host Git"]
fn signature_user_verification_and_browser_binding() {
    let (f, _) = start("sha256", "candidate");
    let store = Store::new();
    let (_service, fd) = configured(&f, USER, &store.options());
    let (key, code) = Key::propose(&fd, 1);
    key.enroll(&f, &fd, &code);
    for flags in [0x09, 0x0c, 0x05, 0x15, 0x4d, 0x8d] {
        let page = prompt(&fd, "signin");
        let form = key.assertion(&client(&page, "get"), &authenticator(flags, 0));
        visit(&fd, "", cookie(&page), &form, HOST, 403);
    }
    let auth = authenticator(0x0d, 0);
    for (from, to) in [
        (HOST, "other.example.org"),
        ("false", "true"),
        ("webauthn.get", "webauthn.create"),
    ] {
        let page = prompt(&fd, "signin");
        let form = key.assertion(&client(&page, "get").replace(from, to), &auth);
        visit(&fd, "", cookie(&page), &form, HOST, 403);
    }
    for field in [&key.id, &key.handle] {
        let page = prompt(&fd, "signin");
        let form = key
            .assertion(&client(&page, "get"), &auth)
            .replace(&b64(field), "AA");
        visit(&fd, "", cookie(&page), &form, HOST, 403);
    }
    let page = prompt(&fd, "signin");
    let mut wrong = auth.clone();
    *wrong.first_mut().unwrap() ^= 1;
    let form = key.assertion(&client(&page, "get"), &wrong);
    visit(&fd, "", cookie(&page), &form, HOST, 403);
    let page = prompt(&fd, "signin");
    let form = key.assertion(&client(&page, "get"), &auth);
    visit(&fd, "", "", &form, HOST, 403);
    let other = prompt(&fd, "signin");
    visit(&fd, "", cookie(&other), &form, HOST, 403);
    let mut forgery = form.clone();
    let at = forgery.rfind('.').unwrap() + 1;
    forgery.replace_range(at..at + 1, "A");
    visit(&fd, "", cookie(&page), &forgery, HOST, 403);
    // A refused answer leaves no trace; one that verified is remembered.
    visit(&fd, "", cookie(&page), &form, HOST, 200);
    visit(&fd, "", cookie(&page), &form, HOST, 403);
    key.login(&fd, 0, 200);
}
