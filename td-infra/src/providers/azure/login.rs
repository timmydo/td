//! Sign-in as a person at the tenant's own page. No client secret, no
//! refresh token, and no account that reaches beyond this deployment.
use super::api::{Api, Bearer};
use super::{resource, Profile, Result};
use crate::parse;
use crate::signin::{self, browse, syntax, Answer, Browser, Secret, Site, MESSAGE};
use std::fmt;
use std::time::Duration;
use td_alloc::format_into;
use td_json::arena::Token;

const FAILED: &str = "Azure sign-in failed";

/// Whom the person should choose on Microsoft's page.
enum Signer<'a> {
    Owner(&'a Profile<'a>),
    Daily(&'a Profile<'a>),
}

impl fmt::Display for Signer<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Owner(p) => write!(f, "Choose the owner of subscription {}.", p.subscription),
            Self::Daily(p) => write!(
                f,
                "Choose the daily account of {}{}, not the subscription's owner.",
                resource::GROUP,
                p.namespace
            ),
        }
    }
}

/// One consent in the browser; the token it gave and its seconds to live.
fn token(
    helper: &str,
    p: &Profile<'_>,
    signer: &Signer<'_>,
    browser: Browser,
    out: &mut [u8],
) -> Result<(usize, u32)> {
    let mut issuer = [0; 96];
    let issuer = format_into(
        &mut issuer,
        format_args!("https://login.microsoftonline.com/{}/v2.0", p.tenant),
    )
    .map_err(|_| FAILED)?;
    let site = Site {
        name: "Microsoft",
        loopback: "localhost",
        issuer,
        signer,
        page: &|link, f| {
            write!(f, "https://login.microsoftonline.com/{}/oauth2/v2.0/authorize?client_id={}&response_type=code&redirect_uri=http%3A%2F%2Flocalhost%3A{}&response_mode=query&scope=https%3A%2F%2Fmanagement.azure.com%2F%2F.default&prompt=select_account&code_challenge={}&code_challenge_method=S256&state={}",
                p.tenant, p.client, link.port, link.challenge, link.state)
        },
    };
    let mut bus = [0; 4096];
    let handoff = signin::handoff(browser, &mut bus)?;
    let mut reply = Secret([0; MESSAGE + 1]);
    let used = browse(&mut std::io::stderr().lock(), &handoff, &site, |answer| {
        let Answer {
            port,
            code,
            verifier,
        } = answer;
        let mut request = Secret([0; MESSAGE]);
        let request = format_into(
            &mut request.0,
            format_args!(
                r#"{{"tenant":"{}","client_id":"{}","code":"{code}","code_verifier":"{verifier}","port":{port}}}"#,
                p.tenant, p.client
            ),
        )
        .map_err(|_| FAILED)?;
        signin::call(
            helper,
            &["azure", "exchange"],
            &[request.as_bytes()],
            Duration::from_secs(100),
            &mut reply.0,
        )
        .map_err(|_| "Azure authorization code exchange failed")
    })?;
    let mut fields = [Token::EMPTY; 8];
    let json = parse(reply.0.get_mut(..used).ok_or(FAILED)?, &mut fields)?;
    let access = json
        .get("access_token")
        .and_then(|v| v.as_str())
        .filter(|v| syntax::token_syntax(v))
        .ok_or(FAILED)?;
    let seconds = json
        .get("expires_in")
        .and_then(|v| v.as_number())
        .and_then(|n| n.parse().ok())
        .ok_or(FAILED)?;
    out.get_mut(..access.len())
        .ok_or(FAILED)?
        .copy_from_slice(access.as_bytes());
    Ok((access.len(), seconds))
}

/// Runs `run` with the subscription owner's token, which stays in memory.
pub(super) fn with_owner(
    helper: &str,
    p: &Profile<'_>,
    browser: Browser,
    run: impl FnOnce(&mut Api<'_>) -> Result<()>,
) -> Result<()> {
    let mut held = Secret([0; syntax::MAX_TOKEN]);
    let (used, _) = token(helper, p, &Signer::Owner(p), browser, &mut held.0)?;
    let access = held.0.get(..used).ok_or(FAILED)?;
    let access = std::str::from_utf8(access).map_err(|_| FAILED)?;
    run(&mut Api::new(helper, Bearer::Held(access)))
}

/// The daily account's token, once it is known to reach this deployment's
/// group and no other.
pub(super) fn daily(
    helper: &str,
    p: &Profile<'_>,
    browser: Browser,
    out: &mut [u8],
) -> Result<usize> {
    let (used, seconds) = token(helper, p, &Signer::Daily(p), browser, out)?;
    // The stored file counts as fresh for 55 minutes.
    if seconds < 3300 {
        return Err("Azure issued a token shorter than 55 minutes");
    }
    let access = out.get(..used).ok_or(FAILED)?;
    let access = std::str::from_utf8(access).map_err(|_| FAILED)?;
    let mut url = [0; 256];
    let url = resource::groups_url(p, &mut url)?;
    let mut own = [0; 64];
    let own = format_into(&mut own, format_args!("{}{}", resource::GROUP, p.namespace))
        .map_err(|_| FAILED)?;
    Api::new(helper, Bearer::Held(access))
        .read(url, |list| {
            let groups = || list.get("value").and_then(|v| v.as_array());
            let count = groups().ok_or(FAILED)?.len();
            if count == 0 {
                return Err("this account sees no resource group, run apply bootstrap for it");
            }
            let same = |name: &str| name.eq_ignore_ascii_case(own);
            if count != 1
                || list.get("nextLink").is_some()
                || !groups()
                    .and_then(|mut list| list.next())
                    .and_then(|g| g.get("name"))
                    .and_then(|n| n.as_str())
                    .is_some_and(same)
            {
                return Err(
                    "this account reaches beyond the deployment's resource group, sign in as the daily account",
                );
            }
            Ok(())
        })?
        .ok_or(FAILED)?;
    Ok(used)
}
