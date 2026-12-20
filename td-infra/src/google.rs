//! The operator's OAuth code and user token stay in this login process
//! and its two fixed-purpose td-net children.
use crate::{admin, parse, profile::Result};
use std::fs;
use std::io::{self, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::{fs::MetadataExt, net::UnixStream};
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use td_alloc::format_into;
use td_json::arena::Token;
use td_primitives::{
    ct, random,
    sha::{Digest, Sha256},
};

mod callback;
mod desktop;
pub(crate) use desktop::Browser;
#[path = "../../net/src/infra/syntax.rs"]
pub(crate) mod syntax;

const CLIENT: &str = "expected the project's private Google desktop OAuth client file";
const FAILED: &str = "Google login failed";
const MESSAGE: usize = 16384;

struct Secret<const N: usize>([u8; N]);
impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        ct::zero(&mut self.0);
    }
}

fn read_client<'a>(path: &Path, buf: &'a mut [u8]) -> Result<&'a mut [u8]> {
    if !path.is_absolute() {
        return Err(CLIENT);
    }
    let (file, meta) = td_fs::open_real_file(path, "desktop client").map_err(|_| CLIENT)?;
    file.try_lock_shared().map_err(|_| CLIENT)?;
    let file = td_fs::HeldLock::new(file);
    let size = usize::try_from(meta.len()).map_err(|_| CLIENT)?;
    if meta.uid() != fs::metadata("/proc/self").map_err(|_| CLIENT)?.uid()
        || meta.mode() & 0o077 != 0
        || meta.nlink() != 1
    {
        return Err(CLIENT);
    }
    (&*file)
        .read_exact(buf.get_mut(..size).ok_or(CLIENT)?)
        .map_err(|_| CLIENT)?;
    let version = |m: &fs::Metadata| (m.ctime(), m.ctime_nsec(), m.len());
    if version(&file.metadata().map_err(|_| CLIENT)?) != version(&meta) {
        return Err(CLIENT);
    }
    buf.get_mut(..size).ok_or(CLIENT)
}

struct Client<'a> {
    id: &'a str,
    secret: &'a str,
}

/// The Google account the person should choose, as they are told.
enum Signer<'a> {
    /// The account bootstrap allowed to impersonate this deployment
    /// account, for an operator login.
    Agent(&'a str),
    /// The project's administrator, whose own token the bootstrap,
    /// cleanup and operator session commands use.
    Administrator(&'a str),
}

impl std::fmt::Display for Signer<'_> {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Agent(account) => write!(
                out,
                "Choose the agent Google account, the one allowed to impersonate {account}."
            ),
            Self::Administrator(project) => {
                write!(out, "Choose the project administrator of {project}.")
            }
        }
    }
}

/// Where the sign-in page opens and whom the person should choose there.
struct Prompt<'a> {
    handoff: desktop::Handoff<'a>,
    signer: Signer<'a>,
}

fn desktop_client<'a>(
    bytes: &'a mut [u8],
    records: &'a mut [Token],
    project: &str,
) -> Result<Client<'a>> {
    let json = parse(bytes, records).map_err(|_| CLIENT)?;
    if json.as_object().ok_or(CLIENT)?.len() != 1 {
        return Err(CLIENT);
    }
    let fields = json.get("installed").ok_or(CLIENT)?;
    let get = |name| fields.get(name).and_then(|v| v.as_str()).ok_or(CLIENT);
    let id = get("client_id")?;
    let secret = get("client_secret")?;
    if get("project_id")? != project || !syntax::desktop_client(id, secret) {
        return Err(CLIENT);
    }
    Ok(Client { id, secret })
}

fn base64url<'a>(raw: &[u8; 32], out: &'a mut [u8; 44]) -> Result<&'a str> {
    td_encoding::base64_into(raw, out).ok_or(FAILED)?;
    for b in out.iter_mut() {
        match *b {
            b'+' => *b = b'-',
            b'/' => *b = b'_',
            _ => (),
        }
    }
    std::str::from_utf8(out.as_slice().strip_suffix(b"=").ok_or(FAILED)?).map_err(|_| FAILED)
}

fn nonce(buf: &mut [u8; 44]) -> Result<&str> {
    let mut raw = Secret([0; 32]);
    random::fill(&mut raw.0).map_err(|_| "cannot generate OAuth randomness")?;
    base64url(&raw.0, buf)
}

pub(crate) fn call(helper: &str, args: &[&str], parts: &[&[u8]], out: &mut [u8]) -> Result<usize> {
    const FAILED: &str = "helper exchange failed";
    let (reader, mut writer) = UnixStream::pair().map_err(|_| FAILED)?;
    writer.set_nonblocking(true).map_err(|_| FAILED)?;
    for part in parts {
        writer.write_all(part).map_err(|_| FAILED)?;
    }
    drop(writer);
    let mut command = Command::new(helper);
    command.env_clear().arg("infra").args(args);
    let input = Stdio::from(OwnedFd::from(reader));
    let (status, size) = admin::exchange_with_input(command, input, Duration::from_secs(100), out)
        .map_err(|_| FAILED)?;
    if status.success() {
        return Ok(size);
    }
    if let ["operator", _, _] = args {
        if let Some(&(_, _, label)) = syntax::OPERATOR_FAILURES
            .iter()
            .find(|&&(code, _, _)| Some(code) == status.code())
        {
            return Err(label);
        }
    }
    Err(FAILED)
}

fn invoke(helper: &str, action: &str, body: &str, out: &mut [u8]) -> Result<usize> {
    call(helper, &["google", action], &[body.as_bytes()], out)
}

fn fresh(expiry: &str, now: i64) -> bool {
    syntax::timestamp(expiry)
        && td_civil::parse_rfc3339(expiry)
            .and_then(|v| v.checked_sub(now))
            .is_some_and(|s| (3300..=3900).contains(&s))
}

fn consent<'a>(
    client: Client<'_>,
    operator: &mut impl Write,
    mut send: impl FnMut(&str, &str, &mut [u8]) -> Result<usize>,
    prompt: &Prompt<'_>,
    user: &'a mut [u8],
    fields: &'a mut [Token],
) -> Result<&'a str> {
    let mut state = Secret([0; 44]);
    let state = nonce(&mut state.0)?;
    let mut verifier = Secret([0; 44]);
    let verifier = nonce(&mut verifier.0)?;
    let mut encoded = [0; 44];
    let challenge = base64url(&Sha256::digest(verifier.as_bytes()), &mut encoded)?;
    let mut code = Secret([0; 4096]);
    let privileged = matches!(prompt.signer, Signer::Administrator(_));
    let (port, code) = callback::receive(
        operator,
        prompt,
        client.id,
        challenge,
        state,
        privileged,
        &mut code.0,
    )?;
    let mut request = Secret([0; MESSAGE]);
    let payload = format_into(&mut request.0, format_args!(
        r#"{{"client_id":"{}","client_secret":"{}","code":"{code}","code_verifier":"{verifier}","port":{port}}}"#,
        client.id, client.secret,
    )).map_err(|_| FAILED)?;
    let used =
        send("exchange", payload, user).map_err(|_| "Google authorization code exchange failed")?;
    let json = parse(user.get_mut(..used).ok_or(FAILED)?, fields)?;
    let access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|v| syntax::token_syntax(v))
        .ok_or(FAILED)?;
    if json.as_object().ok_or(FAILED)?.len() != 1 {
        return Err(FAILED);
    }
    Ok(access)
}

fn authorize(
    client: Client<'_>,
    service_account: &str,
    token: &mut [u8],
    operator: &mut impl Write,
    handoff: desktop::Handoff<'_>,
    mut send: impl FnMut(&str, &str, &mut [u8]) -> Result<usize>,
) -> Result<usize> {
    let mut user = Secret([0; MESSAGE + 1]);
    let mut records = [Token::EMPTY; 8];
    let prompt = Prompt {
        handoff,
        signer: Signer::Agent(service_account),
    };
    let access = consent(
        client,
        operator,
        &mut send,
        &prompt,
        &mut user.0,
        &mut records,
    )?;
    let mut request = Secret([0; MESSAGE]);
    let payload = format_into(
        &mut request.0,
        format_args!(r#"{{"access_token":"{access}","service_account":"{service_account}"}}"#),
    )
    .map_err(|_| FAILED)?;
    let mut reply = Secret([0; MESSAGE + 1]);
    let used = send("impersonate", payload, &mut reply.0)
        .map_err(|_| "Google service account impersonation failed")?;
    let mut fields = [Token::EMPTY; 8];
    let json = parse(reply.0.get_mut(..used).ok_or(FAILED)?, &mut fields)?;
    let credential = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or(FAILED)?;
    let expiry = json
        .get("expire_time")
        .and_then(|v| v.as_str())
        .ok_or(FAILED)?;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|_| FAILED)?;
    if json.as_object().ok_or(FAILED)?.len() != 2
        || !syntax::token_syntax(credential)
        || ct::eq(access.as_bytes(), credential.as_bytes())
        || !fresh(expiry, i64::try_from(now.as_secs()).map_err(|_| FAILED)?)
    {
        return Err(FAILED);
    }
    token
        .get_mut(..credential.len())
        .ok_or(FAILED)?
        .copy_from_slice(credential.as_bytes());
    Ok(credential.len())
}

pub(crate) fn session(
    dir: &str,
    id: &str,
    p: &crate::profile::Profile<'_>,
    client: Option<&str>,
    browser: Browser,
    out: &mut impl Write,
) -> Result<()> {
    use crate::context;
    let mut path = [0; 4096];
    let file = context::path(dir, "gcp.token", &mut path)?;
    let present = match fs::symlink_metadata(file) {
        Ok(meta) => {
            context::check_file(&meta)?;
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(_) => return Err("cannot inspect Google credential"),
    };
    let account = p.gcp().service_account;
    if let Some(client) = client {
        let mut net = [0; 4096];
        let mut token = Secret([0; syntax::MAX_TOKEN]);
        let used = login(
            context::helper(&mut net)?,
            client,
            p.project(),
            account,
            browser,
            &mut token.0,
        )?;
        td_fs::replace(Path::new(file), token.0.get(..used).ok_or(FAILED)?, 0o600)
            .map_err(|_| "cannot store Google credential")?;
    } else if present {
        fs::remove_file(file)
            .and_then(|()| fs::File::open(dir)?.sync_all())
            .map_err(|_| "cannot clear Google credential")?;
    }
    writeln!(
        out,
        r#"{{"context":"{id}","provider":"gcp","service_account":"{account}","login":{}}}"#,
        client.is_some()
    )
    .map_err(|_| "output failed")
}

fn load<'a>(
    file: &str,
    project: &str,
    bytes: &'a mut [u8],
    records: &'a mut [Token],
) -> Result<Client<'a>> {
    desktop_client(read_client(Path::new(file), bytes)?, records, project)
}

/// Signs the project administrator in for one consent and runs `run` with
/// that user's own token.
pub(crate) fn with_operator(
    helper: &str,
    client: &str,
    project: &str,
    browser: Browser,
    run: impl FnOnce(&str) -> Result<()>,
) -> Result<()> {
    let mut bytes = Secret([0; MESSAGE]);
    let mut records = [Token::EMPTY; 128];
    let client = load(client, project, &mut bytes.0, &mut records)?;
    let mut bus = [0; 4096];
    let prompt = Prompt {
        handoff: desktop::handoff(browser, &mut bus)?,
        signer: Signer::Administrator(project),
    };
    let mut user = Secret([0; MESSAGE + 1]);
    let mut fields = [Token::EMPTY; 8];
    let access = consent(
        client,
        &mut io::stderr().lock(),
        |op, body, buf| invoke(helper, op, body, buf),
        &prompt,
        &mut user.0,
        &mut fields,
    )?;
    run(access)
}

fn login(
    helper: &str,
    client: &str,
    project: &str,
    service_account: &str,
    browser: Browser,
    token: &mut [u8],
) -> Result<usize> {
    if !Path::new(helper).is_absolute() {
        return Err("expected absolute td-net path");
    }
    let mut bytes = Secret([0; MESSAGE]);
    let mut records = [Token::EMPTY; 128];
    let client = load(client, project, &mut bytes.0, &mut records)?;
    let mut bus = [0; 4096];
    authorize(
        client,
        service_account,
        token,
        &mut io::stderr().lock(),
        desktop::handoff(browser, &mut bus)?,
        |op, body, out| invoke(helper, op, body, out),
    )
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]
    use super::*;
    use std::net::{Ipv4Addr, TcpStream};
    use std::os::unix::fs::PermissionsExt;

    const FILE: &str = r#"{"installed":{"client_id":"123.apps.googleusercontent.com","client_secret":"private","project_id":"expected"}}"#;

    #[test]
    fn expiry_requires_valid_seconds() {
        assert!(fresh("1970-01-01T01:00:59Z", 59));
        assert!(!fresh("1970-01-01T01:00:99Z", 59));
    }

    #[test]
    fn pkce_rfc7636_appendix_b() {
        let verifier = b"dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(
            base64url(&Sha256::digest(verifier), &mut [0; 44]),
            Ok("E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM")
        );
    }

    #[test]
    fn require_private_desktop_credentials_in_this_project() {
        let dir = td_fs::TempDir::new("google-client").unwrap();
        let path = dir.join("client");
        fs::write(&path, FILE).unwrap();
        let mut buf = [0; 1024];
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let data = read_client(&path, &mut buf).unwrap();
        assert_eq!(
            desktop_client(data, &mut [Token::EMPTY; 32], "expected")
                .unwrap()
                .secret,
            "private"
        );
        assert!(read_client(&path, &mut [0; 2]).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        assert!(read_client(&path, &mut buf).is_err());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let link = dir.join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(read_client(&link, &mut buf).is_err());
        fs::hard_link(&path, dir.join("hard")).unwrap();
        assert!(read_client(&path, &mut buf).is_err());
        for bad in [
            FILE.replace("expected", "wrong"),
            FILE.replace("installed", "web"),
            FILE.replace("private", "bad\\nsecret"),
            FILE.replace("123.", "x&evil=1."),
        ] {
            assert!(
                desktop_client(&mut bad.into_bytes(), &mut [Token::EMPTY; 32], "expected").is_err()
            );
        }
    }

    #[derive(Default)]
    struct Browser {
        prompt: Vec<u8>,
        connection: Option<TcpStream>,
        denied: bool,
    }
    impl Write for Browser {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.prompt.write(bytes)
        }
        fn flush(&mut self) -> io::Result<()> {
            let url = std::str::from_utf8(&self.prompt).unwrap().trim();
            let port = url
                .split_once("127.0.0.1%3A")
                .unwrap()
                .1
                .split_once("%2F")
                .unwrap()
                .0
                .parse::<u16>()
                .unwrap();
            let state = url.split_once("&state=").unwrap().1;
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port))?;
            stream.set_read_timeout(Some(Duration::from_secs(5)))?;
            let answer = if self.denied {
                "error=access_denied"
            } else {
                "code=4%2Fprivate-code"
            };
            write!(
                stream,
                "GET /?state={state}&{answer} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"
            )?;
            self.connection = Some(stream);
            Ok(())
        }
    }

    #[test]
    fn browser_code_redeemed_once_and_only_fresh_impersonated_token_released() {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        for mode in [
            "ok",
            "denied",
            "expired",
            "long",
            "echo",
            "malformed",
            "extra",
        ] {
            let mut browser = Browser {
                denied: mode == "denied",
                ..Default::default()
            };
            let mut token = [0u8; 32];
            let mut calls = Vec::new();
            let mut challenge = String::new();
            let account = "worker@expected.iam.gserviceaccount.com";
            let client = Client {
                id: "123.apps.googleusercontent.com",
                secret: "client-secret",
            };
            let result = authorize(
                client,
                account,
                &mut token,
                &mut browser,
                desktop::Handoff::Print,
                |op, request, out| {
                    calls.push(op.to_string());
                    let reply = if op == "exchange" {
                        let mut input = request.as_bytes().to_vec();
                        let mut fields = [Token::EMPTY; 16];
                        let args = parse(&mut input, &mut fields)?;
                        assert_eq!(args.get("code").unwrap().as_str(), Some("4/private-code"));
                        let verifier = args.get("code_verifier").unwrap().as_str().unwrap();
                        challenge = base64url(&Sha256::digest(verifier.as_bytes()), &mut [0; 44])?
                            .to_string();
                        r#"{"access_token":"user-bearer"}"#.to_string()
                    } else {
                        assert_eq!(
                            request,
                            format!(
                                r#"{{"access_token":"user-bearer","service_account":"{account}"}}"#
                            )
                        );
                        let expiry = td_civil::format_rfc3339_utc(
                            now + match mode {
                                "expired" => -1,
                                "long" => 7200,
                                _ => 3600,
                            },
                        );
                        let access = match mode {
                            "echo" => "user-bearer",
                            "malformed" => "space here",
                            _ => "service-bearer",
                        };
                        let extra = if mode == "extra" {
                            r#","refresh_token":"extra""#
                        } else {
                            ""
                        };
                        format!(r#"{{"access_token":"{access}","expire_time":"{expiry}"{extra}}}"#)
                    };
                    out.get_mut(..reply.len())
                        .unwrap()
                        .copy_from_slice(reply.as_bytes());
                    Ok(reply.len())
                },
            );
            let mut response = String::new();
            browser
                .connection
                .unwrap()
                .read_to_string(&mut response)
                .unwrap();
            let prompt = std::str::from_utf8(&browser.prompt).unwrap();
            assert!(prompt.starts_with(&format!(
                "Choose the agent Google account, the one allowed to impersonate {account}.\n"
            )));
            for secret in [
                "client-secret",
                "private-code",
                "user-bearer",
                "service-bearer",
            ] {
                assert!(!response.contains(secret) && !prompt.contains(secret));
            }
            if browser.denied {
                assert!(calls.is_empty());
                assert!(response.starts_with("HTTP/1.1 400"));
            } else {
                assert_eq!(calls, ["exchange", "impersonate"]);
                assert!(prompt.contains(&format!(
                    "code_challenge={challenge}&code_challenge_method=S256"
                )));
                assert!(response.starts_with("HTTP/1.1 200"));
            }
            if mode == "ok" {
                assert_eq!(
                    token.get(..result.unwrap()),
                    Some(b"service-bearer".as_slice())
                );
            } else {
                assert!(result.is_err(), "{mode}");
                assert_eq!(token, [0; 32]);
            }
        }
    }
}
