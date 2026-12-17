//! One private stdin record and one fixed Google token endpoint per process.
//! Only the two token receipts may reach stdout. Suppress error bodies.
use super::{
    bounded, client, name, object, token_syntax, Client, Duration, Instant, Json, Payload, Request,
    Response, Result, Timing, Url, MAX_TOKEN,
};
use std::io::{self, IsTerminal, Read, Write};

const MAX: usize = 16 * 1024;
const REFUSED: &str = "invalid Google login request";
const FAILED: &str = "Google login failed";
const EXCHANGE: &str = "https://oauth2.googleapis.com/token";
const GRANT: &[u8] =
    br#"{"scope":["https://www.googleapis.com/auth/cloud-platform"],"lifetime":"3600s"}"#;

pub(super) fn run(action: &str) -> Result<()> {
    if !matches!(action, "exchange" | "impersonate")
        || io::stdin().is_terminal()
        || io::stdout().is_terminal()
    {
        return Err(REFUSED);
    }
    let input = read_input(io::stdin().lock())?;
    let mut storage = [0; MAX];
    let post = Post::prepare(action, &input, &mut storage)?;
    post.send(&client()?, &mut io::stdout().lock())
}

fn read_input(reader: impl Read) -> Result<Json> {
    let mut raw = [0; MAX + 2];
    let bytes = bounded(reader, &mut raw, REFUSED)?;
    let bytes = bytes.strip_suffix(b"\n").unwrap_or(bytes);
    let mut scratch = [0; MAX];
    let (input, compact) = object(bytes, &mut scratch, REFUSED)?;
    if bytes != compact.as_bytes() {
        return Err(REFUSED);
    }
    Ok(input)
}

fn unreserved(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"-._~".contains(&b)
}

struct Post<'a> {
    url: Url,
    token: Option<&'a str>,
    body: &'a [u8],
}

impl<'a> Post<'a> {
    fn prepare(action: &str, input: &'a Json, form: &'a mut [u8]) -> Result<Self> {
        let Json::Obj(fields) = input else {
            return Err(REFUSED);
        };
        let text = |key| input.get(key).and_then(Json::as_str).ok_or(REFUSED);
        match (action, fields.len()) {
            ("exchange", 5) => {
                let id = text("client_id")?;
                let secret = text("client_secret")?;
                let code = text("code")?;
                let verifier = text("code_verifier")?;
                let Some(Json::Num(port)) = input.get("port") else {
                    return Err(REFUSED);
                };
                if id.len() > 256
                    || !id
                        .strip_suffix(".apps.googleusercontent.com")
                        .is_some_and(|s| {
                            !s.is_empty()
                                && s.bytes()
                                    .all(|b| b.is_ascii_alphanumeric() || b"-_".contains(&b))
                        })
                    || !(1..=512).contains(&secret.len())
                    || !secret.bytes().all(unreserved)
                    || !(1..=4096).contains(&code.len())
                    || !code
                        .bytes()
                        .all(|b| b.is_ascii_graphic() && !matches!(b, b'"' | b'\\'))
                    || !(43..=128).contains(&verifier.len())
                    || !verifier.bytes().all(unreserved)
                    || !matches!(port.parse::<u16>(), Ok(1024..))
                {
                    return Err(REFUSED);
                }
                let mut redirect = [0; 32];
                let uri =
                    td_alloc::format_into(&mut redirect, format_args!("http://127.0.0.1:{port}/"))
                        .map_err(|_| REFUSED)?;
                let mut writer = io::Cursor::new(&mut *form);
                td_url::form_urlencoded(
                    [
                        ("client_id", id),
                        ("client_secret", secret),
                        ("code", code),
                        ("code_verifier", verifier),
                        ("redirect_uri", uri),
                        ("grant_type", "authorization_code"),
                    ],
                    &mut |s| writer.write_all(s.as_bytes()),
                )
                .map_err(|_| REFUSED)?;
                let len = writer.position() as usize;
                Ok(Self {
                    url: Url::parse_within(EXCHANGE, 256).map_err(|_| REFUSED)?,
                    token: None,
                    body: form.get(..len).ok_or(REFUSED)?,
                })
            }
            ("impersonate", 2) => {
                let token = text("access_token")?;
                let account = text("service_account")?;
                let (user, project) = account
                    .strip_suffix(".iam.gserviceaccount.com")
                    .and_then(|s| s.split_once('@'))
                    .ok_or(REFUSED)?;
                if !token_syntax(token)
                    || ![user, project]
                        .iter()
                        .all(|s| (6..=30).contains(&s.len()) && name(s))
                {
                    return Err(REFUSED);
                }
                let mut path = [0; 256];
                let url = td_alloc::format_into(
                    &mut path,
                    format_args!("https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/{account}:generateAccessToken"),
                )
                .map_err(|_| REFUSED)?;
                Ok(Self {
                    url: Url::parse_within(url, 256).map_err(|_| REFUSED)?,
                    token: Some(token),
                    body: GRANT,
                })
            }
            _ => Err(REFUSED),
        }
    }

    fn send(&self, client: &Client, out: &mut impl Write) -> Result<()> {
        let mut auth = [0; MAX_TOKEN + 7];
        let fields: &[(&str, &str)] = if let Some(token) = self.token {
            let header = td_alloc::format_into(&mut auth, format_args!("Bearer {token}"))
                .map_err(|_| REFUSED)?;
            &[
                ("authorization", header),
                ("content-type", "application/json"),
                ("accept", "application/json"),
            ]
        } else {
            &[
                ("content-type", "application/x-www-form-urlencoded"),
                ("accept", "application/json"),
            ]
        };
        let timing = Timing {
            deadline: Some(Instant::now() + Duration::from_secs(45)),
            ..Timing::default()
        };
        let response = client
            .send(
                Request {
                    method: "POST",
                    url: &self.url,
                    fields,
                    body: Some(Payload::Bytes(self.body)),
                },
                timing,
            )
            .map_err(|_| FAILED)?;
        self.reply(response, out)
    }

    fn reply(&self, response: Response, out: &mut impl Write) -> Result<()> {
        if response.status != 200
            || !response.delimited()
            || response
                .header_values("content-encoding")
                .any(|s| !s.eq_ignore_ascii_case(b"identity"))
        {
            return Err(FAILED);
        }
        let mut raw = [0; MAX + 1];
        let bytes = bounded(response.into_body(), &mut raw, FAILED)?;
        let mut compact = [0; MAX];
        let (body, _) = object(bytes, &mut compact, FAILED)?;
        if body.get("error").is_some() || body.get("errors").is_some() {
            return Err(FAILED);
        }
        let text = |k| body.get(k).and_then(Json::as_str).ok_or(FAILED);
        if let Some(user) = self.token {
            let token = text("accessToken")?;
            let until = text("expireTime")?;
            if !token_syntax(token) || token == user || !timestamp(until) {
                return Err(FAILED);
            }
            writeln!(
                out,
                r#"{{"access_token":"{token}","expire_time":"{until}"}}"#
            )
        } else {
            let token = text("access_token")?;
            if !token_syntax(token) || !text("token_type")?.eq_ignore_ascii_case("Bearer") {
                return Err(FAILED);
            }
            writeln!(out, r#"{{"access_token":"{token}"}}"#)
        }
        .and_then(|()| out.flush())
        .map_err(|_| FAILED)
    }
}

// Google emits UTC with 0, 3, 6 or 9 fractional digits. The operator
// validates calendar values and lifetime before publishing the credential.
fn timestamp(s: &str) -> bool {
    let Some(text) = s.strip_suffix('Z') else {
        return false;
    };
    let whole = if let Some((whole, frac)) = text.split_once('.') {
        if !matches!(frac.len(), 3 | 6 | 9) || !frac.bytes().all(|b| b.is_ascii_digit()) {
            return false;
        }
        whole
    } else {
        text
    };
    let shape = b"####-##-##T##:##:##";
    whole.len() == shape.len()
        && whole.bytes().zip(shape).all(|(b, &c)| {
            if c == b'#' {
                b.is_ascii_digit()
            } else {
                b == c
            }
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::infra::tests::with_provider;

    const OAUTH: &str = r#"{"client_id":"123-a.apps.googleusercontent.com","client_secret":"GOCSPX-a","code":"4/a+b&state=x","code_verifier":"abcdefghijklmnopqrstuvwxyz0123456789-._~123","port":2345}"#;
    const ACCOUNT: &str = r#"{"access_token":"User-Token","service_account":"td-infra@forge-test.iam.gserviceaccount.com"}"#;
    const FORM: &[u8] = b"client_id=123-a.apps.googleusercontent.com&client_secret=GOCSPX-a&code=4%2Fa%2Bb%26state%3Dx&code_verifier=abcdefghijklmnopqrstuvwxyz0123456789-._%7E123&redirect_uri=http%3A%2F%2F127.0.0.1%3A2345%2F&grant_type=authorization_code";
    const ENDPOINT: &str = "https://iamcredentials.googleapis.com/v1/projects/-/serviceAccounts/td-infra@forge-test.iam.gserviceaccount.com:generateAccessToken";

    fn probe(impersonate: bool, status: u16, reply: &str) -> Result<String> {
        let (action, input, url, payload) = if impersonate {
            ("impersonate", ACCOUNT, ENDPOINT, GRANT)
        } else {
            (
                "exchange",
                OAUTH,
                "https://oauth2.googleapis.com/token",
                FORM,
            )
        };
        let parsed = read_input(input.as_bytes()).unwrap();
        let mut buf = [0; MAX];
        let mut post = Post::prepare(action, &parsed, &mut buf).unwrap();
        assert_eq!(post.url.text(), url);
        let target = post.url.path_and_query().to_owned();
        with_provider(
            "POST",
            &target,
            payload,
            status,
            reply,
            |head| {
                if impersonate {
                    assert!(head.contains("\r\nauthorization: Bearer User-Token\r\n"));
                    assert!(head.contains("\r\ncontent-type: application/json\r\n"));
                } else {
                    assert!(!head.to_ascii_lowercase().contains("authorization:"));
                    assert!(
                        head.contains("\r\ncontent-type: application/x-www-form-urlencoded\r\n")
                    );
                }
            },
            |client, local, out| {
                post.url = local;
                post.send(client, out)
            },
        )
    }

    #[test]
    fn emits_only_the_requested_grant() {
        let login = r#"{"access_token":"User-Token","refresh_token":"dropme","expires_in":3600,"token_type":"Bearer"}"#;
        let grant = r#"{"accessToken":"agent-token==","expireTime":"2026-12-11T20:35:00.123Z"}"#;
        assert_eq!(
            probe(false, 200, login).unwrap(),
            "{\"access_token\":\"User-Token\"}\n"
        );
        assert_eq!(
            probe(true, 200, grant).unwrap(),
            "{\"access_token\":\"agent-token==\",\"expire_time\":\"2026-12-11T20:35:00.123Z\"}\n"
        );
        assert_eq!(probe(false, 302, login), Err(FAILED));
        assert_eq!(probe(true, 401, grant), Err(FAILED));
        for bad in [
            login.replace("Bearer", "Basic"),
            login.replace("User-Token", r#"bad\rtoken"#),
            login.replace("User-Token", &"x".repeat(MAX_TOKEN + 1)),
            login.replace("User-Token", &"x".repeat(MAX)),
            login.replace("expires_in", "error"),
            login.replace("refresh_token", "access_token"),
        ] {
            assert_eq!(probe(false, 200, &bad), Err(FAILED));
        }
        for bad in [
            grant.replace("agent-token==", "User-Token"),
            grant.replace(".123Z", ".12Z"),
            grant.replace(".123Z", r#"\\Z"#),
            grant.replace("expireTime", "unexpected"),
        ] {
            assert_eq!(probe(true, 200, &bad), Err(FAILED));
        }
    }

    #[test]
    fn accepts_only_bounded_login_fields() {
        let accepts = |action, input: &str| {
            let mut form = [0; MAX];
            read_input(input.as_bytes()).is_ok_and(|j| Post::prepare(action, &j, &mut form).is_ok())
        };
        assert!(accepts("exchange", &format!("{OAUTH}\n")));
        assert!(!accepts("impersonate", OAUTH));
        assert!(!accepts("refresh", ACCOUNT));
        for bad in [
            OAUTH.replace("2345", "1023"),
            OAUTH.replace("2345", "65536"),
            OAUTH.replace("2345", "2345.0"),
            OAUTH.replace("2345", r#"2345,"redirect_uri":"x""#),
            OAUTH.replace("123-a.", ""),
            OAUTH.replace("123-a.", "id&x=1."),
            OAUTH.replace("GOCSPX-a", ""),
            OAUTH.replace("~123", "~12"),
            OAUTH.replace("~123", "~+23"),
            OAUTH.replace("4/a", r#"4\u0000"#),
            OAUTH.replace("4/a", &"x".repeat(MAX)),
            format!(" {OAUTH}"),
            format!("{OAUTH}\n\n"),
        ] {
            assert!(!accepts("exchange", &bad));
        }
        for bad in [
            ACCOUNT.replace("td-infra@", "../td-infra@"),
            ACCOUNT.replace("forge-test.", "forge-test/?x=1."),
            ACCOUNT.replace("forge-test.", "x."),
            ACCOUNT.replace(".com", ".com:signBlob"),
            ACCOUNT.replace("User-Token", r#"token\n"#),
            ACCOUNT.replace("User-Token", &"x".repeat(MAX_TOKEN + 1)),
            ACCOUNT.replace("User-Token", r#"x","scope":"x"#),
        ] {
            assert!(!accepts("impersonate", &bad));
        }
    }
}
