//! One response on a fresh IPv4 loopback listener. Neither the code
//! nor any value supplied by a browser is echoed.
use super::desktop::{self, Handoff};
use super::{ct, format_into, Prompt, Result, Secret, MESSAGE};
use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::time::{Duration, Instant};

const LOGIN: Duration = Duration::from_secs(300);
const PEER: Duration = Duration::from_secs(3);
const IO: &str = "cannot receive Google login on IPv4 loopback";
const EXPIRED: &str = "Google login expired";
const DENIED: &str = "Google authorization denied";

fn decode<'a>(text: &str, out: &'a mut [u8]) -> Option<&'a str> {
    let mut input = text.bytes();
    let mut len = 0;
    while let Some(b) = input.next() {
        let byte = match b {
            b'%' => {
                let mut digit = || char::from(input.next()?).to_digit(16);
                u8::try_from(digit()? * 16 + digit()?).ok()?
            }
            b'+' => return None,
            _ => b,
        };
        if !byte.is_ascii_graphic() || matches!(byte, b'"' | b'\\') {
            return None;
        }
        *out.get_mut(len)? = byte;
        len += 1;
    }
    std::str::from_utf8(out.get(..len)?)
        .ok()
        .filter(|s| !s.is_empty())
}

fn query<'a>(request: &'a str, host: &str) -> Option<&'a str> {
    let mut lines = request.strip_suffix("\r\n\r\n")?.split("\r\n");
    let args = lines
        .next()?
        .strip_prefix("GET /?")?
        .strip_suffix(" HTTP/1.1")?;
    if !args.bytes().all(|b| b.is_ascii_graphic() && b != b'#') {
        return None;
    }
    let mut found = false;
    for line in lines {
        let (name, value) = line.split_once(':')?;
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
            || name.eq_ignore_ascii_case("transfer-encoding")
            || name.eq_ignore_ascii_case("content-length")
        {
            return None;
        }
        if name.eq_ignore_ascii_case("host") {
            if found || value.trim_matches([' ', '\t']) != host {
                return None;
            }
            found = true;
        }
    }
    found.then_some(args)
}

fn response(args: &str, state: &str, code: &mut [u8]) -> Option<Result<usize>> {
    let mut supplied = None;
    let mut value = None;
    let mut issuer = false;
    for pair in args.split('&') {
        let (key, field) = pair.split_once('=')?;
        if key.is_empty()
            || !key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return None;
        }
        match key {
            "code" if value.is_none() => value = Some(Ok(field)),
            "error" if value.is_none() => value = Some(Err(DENIED)),
            "state" if supplied.is_none() => supplied = Some(field),
            "iss" if !issuer && decode(field, &mut [0; 64])? == "https://accounts.google.com" => {
                issuer = true
            }
            "state" | "code" | "error" | "iss" => return None,
            _ => (),
        }
    }
    if !ct::eq(supplied?.as_bytes(), state.as_bytes()) {
        return None;
    }
    Some(match value? {
        Ok(field) => Ok(decode(field, code)?.len()),
        Err(reason) => Err(reason),
    })
}

fn request<'a>(stream: &mut TcpStream, until: Instant, buffer: &'a mut [u8]) -> Option<&'a str> {
    let mut n = 0;
    loop {
        let left = until.checked_duration_since(Instant::now())?;
        stream.set_read_timeout(Some(left)).ok()?;
        let prior = n;
        let count = stream.read(buffer.get_mut(n..)?).ok()?;
        if count == 0 || Instant::now() >= until {
            return None;
        }
        n += count;
        if buffer
            .get(prior.saturating_sub(3)..n)?
            .windows(4)
            .any(|v| v == b"\r\n\r\n")
        {
            return std::str::from_utf8(buffer.get(..n)?).ok();
        }
    }
}

pub(super) fn receive<'a>(
    operator: &mut impl Write,
    prompt: &Prompt<'_>,
    id: &str,
    challenge: &str,
    state: &str,
    privileged: bool,
    code: &'a mut [u8],
) -> Result<(u16, &'a str)> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(|_| IO)?;
    listener.set_nonblocking(true).map_err(|_| IO)?;
    let port = listener.local_addr().map_err(|_| IO)?.port();
    if port < 1024 {
        return Err(IO);
    }
    let mut host = [0; 32];
    let host = format_into(&mut host, format_args!("127.0.0.1:{port}")).map_err(|_| IO)?;
    let until = Instant::now().checked_add(LOGIN).ok_or(IO)?;
    let prompt_kind = if privileged {
        "select_account%20consent"
    } else {
        "select_account"
    };
    let mut url = Secret([0; 2048]);
    let url = format_into(&mut url.0, format_args!("https://accounts.google.com/o/oauth2/v2/auth?client_id={id}&response_type=code&redirect_uri=http%3A%2F%2F127.0.0.1%3A{port}%2F&scope=https%3A%2F%2Fwww.googleapis.com%2Fauth%2Fcloud-platform&access_type=online&prompt={prompt_kind}&code_challenge={challenge}&code_challenge_method=S256&state={state}")).map_err(|_| IO)?;
    match prompt.handoff {
        Handoff::Print => {
            writeln!(operator, "{}", prompt.signer).map_err(|_| IO)?;
            writeln!(
                operator,
                "Open this URL on this computer in the next five minutes. Keep it private."
            )
            .map_err(|_| IO)?;
            writeln!(operator, "{url}").map_err(|_| IO)?;
        }
        Handoff::Desktop(bus) => {
            desktop::open(bus, url, operator)?;
            writeln!(
                operator,
                "td-infra: the Google sign-in page is open in Firefox on this computer.\n{}\nApprove there within five minutes; td-infra waits for Google's answer.",
                prompt.signer
            )
            .map_err(|_| IO)?;
        }
    }
    operator.flush().map_err(|_| IO)?;

    let mut buffer = Secret([0; MESSAGE]);
    let mut attempts = 0;
    while Instant::now() < until && attempts < 32 {
        let (mut stream, peer) = match listener.accept() {
            Ok(connection) => connection,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(25));
                continue;
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(IO),
        };
        attempts += 1;
        if !peer.ip().is_loopback() {
            continue;
        }
        let deadline = until.min(Instant::now().checked_add(PEER).ok_or(IO)?);
        let answer = request(&mut stream, deadline, &mut buffer.0)
            .and_then(|text| query(text, host))
            .and_then(|args| response(args, state, code));
        let status = if matches!(answer, Some(Ok(_))) {
            "200 OK"
        } else {
            "400 Bad Request"
        };
        if stream.set_nonblocking(true).is_ok() {
            let _ = write!(stream, "HTTP/1.1 {status}\r\nConnection: close\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nContent-Type: text/plain\r\n\r\nCheck td-infra in your terminal. You can close this tab.");
        }
        if let Some(result) = answer {
            let value = code.get(..result?).ok_or(IO)?;
            return Ok((port, std::str::from_utf8(value).map_err(|_| IO)?));
        }
    }
    Err(EXPIRED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn header_must_address_this_listener() {
        let host = "127.0.0.1:3030";
        let path = "/?state=s&code=x";
        assert_eq!(
            query(
                &format!("GET {path} HTTP/1.1\r\nhOst: {host}\r\n\r\n"),
                host
            ),
            Some("state=s&code=x")
        );
        for extra in [
            "Host: example.com",
            "Host: 127.0.0.1:4040",
            "Host: 127.0.0.1:3030\r\nHost: example.com",
            "Host: 127.0.0.1:3030\r\nContent-Length: 4",
            "Host: 127.0.0.1:3030\r\nTransfer-Encoding: chunked",
            "Host: 127.0.0.1:3030\r\n Folded: no",
            "",
        ] {
            assert!(query(&format!("GET {path} HTTP/1.1\r\n{extra}\r\n\r\n"), host).is_none());
        }
        assert!(query(
            &format!("POST {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"),
            host
        )
        .is_none());
    }

    #[test]
    fn only_one_matching_state_and_code_or_denial() {
        let mut code = [0; 6];
        assert_eq!(
            response(
                "scope=x&code=4%2F%2B%3D&iss=https%3A%2F%2Faccounts.google.com&state=s",
                "s",
                &mut code
            ),
            Some(Ok(4))
        );
        assert_eq!(code, *b"4/+=\0\0");
        assert_eq!(
            response("state=s&error=access_denied", "s", &mut code),
            Some(Err(DENIED))
        );
        for input in [
            "code=x",
            "state=s",
            "state=x&code=x",
            "state=x&error=y",
            "state=x&state=s&code=x",
            "state=s&%73tate=x&code=x",
            "state=s&code=x&code=y",
            "state=s&code=x&error=y",
            "state=s&code=x&iss=other",
            "state=s&code=",
            "state=s&code=%0d",
            "state=s&code=%22",
            "state=s&code=%5c",
            "state=s&code=%ff",
            "state=s&code=%Z0",
            "state=s&code=+",
            "state=s&code=%",
            "state=s&code=toolong",
        ] {
            assert_eq!(response(input, "s", &mut code), None, "{input}");
        }
    }
}
